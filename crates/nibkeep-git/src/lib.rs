//! The person's own Git, run for the repositories in NibKeep's folders, with their settings and
//! credentials: reading what a repository's remotes, branch and commit are, finding the work
//! that only this computer holds, and cloning what other devices recorded, once the engine
//! has said a clone may take it. The engine knows nothing of Git: `nib` and apps run
//! it through this crate, alike ([technical design: places by commits]).
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use nibkeep_base::{EntityId, SpaceId};
use nibkeep_node::{GitReader, GitRepository, Library, ToClone, programs};

/// Clears from a command of Git the variables that would make it work on another repository
/// than the folder it is given, as a hook or an alias of Git that runs `nib` sets them.
pub fn clear_variables(git: &mut Command) {
	for variable in [
		"GIT_DIR",
		"GIT_WORK_TREE",
		"GIT_INDEX_FILE",
		"GIT_OBJECT_DIRECTORY",
		"GIT_ALTERNATE_OBJECT_DIRECTORIES",
		"GIT_COMMON_DIR",
		"GIT_NAMESPACE",
		"GIT_PREFIX",
		"GIT_CEILING_DIRECTORIES",
		"GIT_DISCOVERY_ACROSS_FILESYSTEM",
		"GIT_CONFIG",
		"GIT_CONFIG_PARAMETERS",
		"GIT_CONFIG_COUNT",
		"GIT_SHALLOW_FILE",
		"GIT_GRAFT_FILE",
		"GIT_REPLACE_REF_BASE",
		"GIT_NO_REPLACE_OBJECTS",
		"GIT_IMPLICIT_WORK_TREE",
		"GIT_QUARANTINE_PATH",
		"GIT_INTERNAL_SUPER_PREFIX",
	] {
		git.env_remove(variable);
	}
}

/// The person's Git: its program and the variables it runs with, apart from the
/// environment, so that what reads with it may be handed on.
#[derive(Clone, Debug)]
pub struct Git {
	program: OsString,
	variables: Vec<(OsString, Option<OsString>)>,
}

impl Git {
	/// The `git` that is installed here ([`programs::installed`]), with none of the variables that would point it
	/// elsewhere.
	#[must_use]
	pub fn person() -> Self {
		let mut git = programs::installed("git");
		clear_variables(&mut git);
		Self::from_template(&git)
	}

	/// The Git of a template: its program, and the variables it sets or takes away, as a
	/// test sets them.
	#[must_use]
	pub fn from_template(template: &Command) -> Self {
		Self {
			program: template.get_program().to_owned(),
			variables: template
				.get_envs()
				.map(|(key, value)| (key.to_owned(), value.map(ToOwned::to_owned)))
				.collect(),
		}
	}

	/// A command of it, to give arguments to.
	#[expect(
		clippy::disallowed_methods,
		reason = "the program that is installed here, by its full path, or a test's own"
	)]
	fn command(&self) -> Command {
		let mut command = Command::new(&self.program);
		for (key, value) in &self.variables {
			match value {
				Some(value) => command.env(key, value),
				None => command.env_remove(key),
			};
		}
		command
	}

	/// Runs it in `folder` with `arguments`, reading nothing from the terminal, never
	/// looking for a repository above `folder`, and taking no lock it need not, so that the
	/// person's own Git is never in its way, and returns what it wrote, trimmed, if it
	/// succeeded.
	///
	/// The repository may have come in an archive, with settings and hooks that someone else
	/// wrote, and nobody chose to run Git in it. So none of the programs that they name runs:
	/// not what watches the files, no hook, and nothing that fetches an object that a partial
	/// clone lacks. `core.hooksPath` holds off only the hooks in files: those that settings name,
	/// `hook.NAME.command`, run as Git writes the index, which it does not with
	/// `GIT_OPTIONAL_LOCKS` at 0 and a command that only reads. What filters a file's content is for the caller to look for
	/// ([`Git::names_filters`]).
	fn run(&self, folder: &Path, arguments: &[&str]) -> Option<String> {
		let mut git = self.command();
		git.args([
			"-c",
			"core.fsmonitor=false",
			"-c",
			"core.hooksPath=/dev/null",
		])
		.arg("-C")
		.arg(folder)
		.args(arguments)
		.env("GIT_NO_LAZY_FETCH", "1")
		// For a Git that does not know the former: no transport may be used.
		.env("GIT_ALLOW_PROTOCOL", "");
		if let Some(parent) = folder.parent() {
			git.env("GIT_CEILING_DIRECTORIES", parent);
		}
		// A program with no console of its own, as `nibsync`, would show one for each run.
		#[cfg(windows)]
		{
			const CREATE_NO_WINDOW: u32 = 0x0800_0000;
			std::os::windows::process::CommandExt::creation_flags(&mut git, CREATE_NO_WINDOW);
		}
		let output = git
			.env("GIT_OPTIONAL_LOCKS", "0")
			.env("GIT_TERMINAL_PROMPT", "0")
			.stdin(Stdio::null())
			.stderr(Stdio::null())
			.output()
			.ok()?;
		output
			.status
			.success()
			.then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
	}

	/// What Git says of the repositories at `paths` in the folder at `root`: their remotes,
	/// branch, the remote the branch follows, and commit. One that Git cannot read is left
	/// out, which leaves it as the space records it.
	#[must_use]
	pub fn describe(&self, root: &Path, paths: &[String]) -> Vec<GitRepository> {
		paths
			.iter()
			.filter_map(|path| self.describe_one(&root.join(path), path))
			.collect()
	}

	/// It as what reads the repositories in live places, for the program that keeps those in
	/// step.
	#[must_use]
	pub fn into_reader(self) -> GitReader {
		GitReader::new(move |root, paths| self.describe(root, paths))
	}

	/// What Git says of the repository in `folder`, at `path` in the place: its own, never one
	/// above it, with the remotes of its own settings, each at the address it fetches from,
	/// its first.
	#[must_use]
	pub fn describe_one(&self, folder: &Path, path: &str) -> Option<GitRepository> {
		// A folder that holds no repository of its own is left as it is.
		if !self.holds_own(folder) {
			return None;
		}
		let mut remotes: Vec<(String, String)> = Vec::new();
		let listed = self
			.run(
				folder,
				&["config", "--local", "--get-regexp", r"^remote\..*\.url$"],
			)
			.unwrap_or_default();
		for line in listed.lines() {
			if let Some((key, address)) = line.split_once(' ')
				&& let Some(name) = key
					.strip_prefix("remote.")
					.and_then(|rest| rest.strip_suffix(".url"))
				&& !remotes.iter().any(|(known, _)| known == name)
			{
				remotes.push((name.to_owned(), address.to_owned()));
			}
		}
		let branch = self
			.run(folder, &["symbolic-ref", "--quiet", "--short", "HEAD"])
			.filter(|branch| !branch.is_empty());
		let follows = branch.as_ref().and_then(|branch| {
			let setting = |key: &str| {
				self.run(
					folder,
					&["config", "--get", &format!("branch.{branch}.{key}")],
				)
			};
			// Git takes an address there too: only a remote's name is the upstream.
			let remote = setting("remote")
				.filter(|remote| remotes.iter().any(|(name, _)| name == remote))?;
			// Nor is it one if what it follows there is no branch, such as a pull request.
			let there = setting("merge")?.strip_prefix("refs/heads/")?.to_owned();
			Some((remote, there))
		});
		let (upstream, upstream_branch) = follows.unzip();
		Some(GitRepository {
			path: path.to_owned(),
			remotes,
			branch,
			upstream,
			upstream_branch,
			commit: self.head(folder),
		})
	}

	/// The work that the repository in `folder` holds and its remotes lack: changes not
	/// committed, commits not pushed, a pinned commit that it has and no remote has, or no
	/// remote at all. A reference brings back only what a remote holds. Stashes are left
	/// out: work set aside on purpose, which Git never pushes, so they would name the
	/// repository for good. What changed inside a submodule is left out too; and a repository
	/// whose own settings name filters is not looked through for changes, which the answer says.
	#[must_use]
	pub fn work_only_here(&self, folder: &Path, pinned: Option<&str>) -> Vec<String> {
		let mut work = Vec::new();
		if !self.holds_own(folder) {
			return work;
		}
		let has_remote = self
			.run(folder, &["remote"])
			.is_some_and(|remotes| !remotes.is_empty());
		if self.names_filters(folder) {
			work.push("changes not looked for, as its settings name programs to run".to_owned());
		} else if self
			// For a submodule's changes, Git would run in it, with its settings.
			.run(
				folder,
				&["status", "--porcelain", "--ignore-submodules=dirty"],
			)
			.is_some_and(|changes| !changes.is_empty())
		{
			work.push("changes not committed".to_owned());
		}
		if !has_remote {
			work.push("no remote at all".to_owned());
		} else if let Some(count) = self
			.run(
				folder,
				&["rev-list", "--count", "--branches", "--not", "--remotes"],
			)
			.and_then(|count| count.parse::<u64>().ok())
			.filter(|count| *count > 0)
		{
			let commits = if count == 1 { "commit" } else { "commits" };
			work.push(format!("{count} {commits} not pushed"));
		}
		// A pinned commit this clone does not have is no work of this computer's.
		if let Some(pinned) = pinned
			&& has_remote
			&& self
				.run(folder, &["cat-file", "-e", &format!("{pinned}^{{commit}}")])
				.is_some()
			&& self
				.run(folder, &["branch", "--remotes", "--contains", pinned])
				.is_none_or(|branches| branches.is_empty())
		{
			work.push("the pinned commit, which no remote has".to_owned());
		}
		work
	}

	/// Whether the settings of the repository in `folder` itself, not the person's or the
	/// system's, name filters, programs that Git runs on the content of files to tell whether
	/// they changed; or whether Git cannot tell.
	fn names_filters(&self, folder: &Path) -> bool {
		// Each line starts with where the setting stands. The pattern takes every repository
		// that Git reads, as `core.repositoryformatversion` is always there, so that an answer
		// without filters is told apart from none.
		let pattern = r"^(filter\..*|core\.repositoryformatversion)$";
		self.run(
			folder,
			&[
				"config",
				"--show-scope",
				"--includes",
				"--name-only",
				"--get-regexp",
				pattern,
			],
		)
		.is_none_or(|settings| {
			settings.lines().any(|line| {
				line.split_once('\t').is_none_or(|(scope, name)| {
					name.starts_with("filter.") && !matches!(scope, "system" | "global")
				})
			})
		})
	}

	/// The commit that the repository in `folder` has checked out, in full.
	#[must_use]
	pub fn head(&self, folder: &Path) -> Option<String> {
		if !self.holds_own(folder) {
			return None;
		}
		self.run(folder, &["rev-parse", "--verify", "--quiet", "HEAD"])
			.filter(|commit| !commit.is_empty())
	}

	/// Whether `folder` holds a repository of its own: a `.git` folder in it, never a file
	/// that points elsewhere, as a worktree's or a submodule's does, and Git takes `folder`
	/// for the top of its working tree, never a folder above it.
	fn holds_own(&self, folder: &Path) -> bool {
		if !std::fs::symlink_metadata(folder.join(".git")).is_ok_and(|metadata| metadata.is_dir()) {
			return false;
		}
		let Some(top) = self.run(folder, &["rev-parse", "--show-toplevel"]) else {
			return false;
		};
		let same = |path: &Path| std::fs::canonicalize(path).ok();
		same(Path::new(&top)).is_some_and(|top| Some(top) == same(folder))
	}

	/// Clones a repository into `folder`, empty and checked by the engine, as `to` says:
	/// from its remote, with the address after `--` so that Git never reads it as an option,
	/// no submodule, its other remotes added, and its branch checked out, by its own name if
	/// the remote has it by another, at its pinned commit if it has one. Only a repository
	/// the engine did not refuse comes here. Git runs in `folder`, as it takes a folder of the
	/// address's name where it runs for what to clone, which none is there. It speaks English
	/// here, so that what it says can be told apart.
	///
	/// # Errors
	///
	/// Returns what Git said, if a step failed.
	pub fn clone(&self, to: &ToClone, folder: &Path) -> Result<(), String> {
		let mut cloning = self.cloning();
		cloning
			.args(["clone", "--quiet", "--no-recurse-submodules"])
			.arg(format!("--origin={}", to.remote));
		if cfg!(windows) {
			// Kept in the clone's own settings, as Git reads such paths only with it there.
			cloning.arg("--config=core.longpaths=true");
		}
		if let Some(branch) = to.remote_branch.as_ref().or(to.branch.as_ref()) {
			cloning.arg(format!("--branch={branch}"));
		}
		cloning.args(["--", &to.address, "."]).current_dir(folder);
		checked(cloning)?;
		if let (Some(branch), Some(there)) = (&to.branch, &to.remote_branch) {
			// It follows the same branch under its new name. Forced, as Windows and macOS take
			// two names that differ in case alone for one, which Git then says is there; the
			// clone has no other branch to lose.
			let mut renaming = self.command();
			renaming
				.arg("-C")
				.arg(folder)
				.args(["branch", "--move", "--force", "--"])
				.args([there, branch]);
			checked(renaming)?;
		}
		for (name, address) in &to.others {
			let mut adding = self.command();
			adding
				.arg("-C")
				.arg(folder)
				.args(["remote", "add", "--"])
				.arg(name)
				.arg(address);
			checked(adding)?;
		}
		if let Some(pinned) = &to.pinned {
			let mut resetting = self.cloning();
			resetting
				.arg("-C")
				.arg(folder)
				.args(["reset", "--hard", "--quiet"])
				.arg(pinned);
			checked(resetting)?;
		}
		Ok(())
	}

	/// A command of it that writes a clone's files, in a folder that the engine then moves to
	/// the clone's place: over none of the transports that Git keeps for addresses which the
	/// person gives it, as this one came from another device, but where their own settings allow
	/// one, such as a folder's; with no daemon left to watch the folder, which would hold it there
	/// on Windows, and with paths longer than Windows' 260 characters, also those of the
	/// clone's `.git`, as the folder's own path is longer than the place's.
	fn cloning(&self) -> Command {
		let mut command = self.command();
		command
			.args(["-c", "core.fsmonitor=false", "-c", "core.longpaths=true"])
			.env("GIT_PROTOCOL_FROM_USER", "0");
		command
	}
}

impl Git {
	/// Clones a repository that the folder `folder` of `space` records, and its copy here does
	/// not hold, into the hidden folder the engine makes for it, and has the engine put the
	/// clone in its place and record it, as `nib clone` and `nib pull` do. A clone that fails
	/// is removed, with the folders made for it; one whose branch no remote has takes the
	/// remote's own branch instead.
	///
	/// # Errors
	///
	/// Returns why, if the engine gives the clone no place, Git fails or cannot read the
	/// clone, or the clone cannot go to its place or be recorded, as when something came
	/// there, or the repository moved or was deleted elsewhere, meanwhile.
	pub fn clone_recorded(
		&self,
		library: &Library,
		(space, folder): (SpaceId, EntityId),
		repository: &ToClone,
	) -> Result<(), String> {
		let mut place = library
			.prepare_clone(space, folder, repository)
			.map_err(|error| error.to_string())?;
		let mut cloned = self.clone(repository, &place.folder);
		if let Err(why) = &cloned
			&& repository.branch.is_some()
			&& why.contains("not found in upstream")
		{
			drop(place);
			let without_branch = ToClone {
				branch: None,
				remote_branch: None,
				..repository.clone()
			};
			place = library
				.prepare_clone(space, folder, repository)
				.map_err(|error| error.to_string())?;
			cloned = self.clone(&without_branch, &place.folder);
		}
		cloned?;
		let described = self
			.describe_one(&place.folder, &repository.path)
			.ok_or("Git cannot read the clone")?;
		// Moved or deleted elsewhere meanwhile: the clone goes, and an update tells.
		library
			.repository_cloned(space, folder, (repository, &described), place)
			.map_err(|error| error.to_string())
	}
}

/// Runs a command of Git, its prompts on the terminal, as for credentials, in English, and
/// returns what it said on failure.
fn checked(mut command: Command) -> Result<(), String> {
	let output = command
		.env("LC_ALL", "C")
		.env_remove("LANGUAGE")
		.stdout(Stdio::null())
		.output()
		.map_err(|error| format!("Git could not run: {error}"))?;
	if output.status.success() {
		Ok(())
	} else {
		let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
		Err(if said.is_empty() {
			format!("Git failed: {}", output.status)
		} else {
			said
		})
	}
}
