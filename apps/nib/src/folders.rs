//! Places by commits: folders of a space that this device keeps on its disk, with every
//! version, as Git keeps a working tree ([technical design: places by commits]). Their
//! commands are named as Git, Mercurial, Subversion, Fossil and Jujutsu name theirs, and each
//! works in the place that holds the current folder, unless it names a folder; `nib init` in a
//! library makes one.
//!
//! [technical design: places by commits]: https://github.com/nibkeep/nibkeep/blob/main/docs/Technical-design.md#155-places-by-commits

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use nibkeep_base::{EntityId, SpaceId};
use nibkeep_git::Git;
use nibkeep_node::{
	BlameLine, Change, Commit, Committed, CommittedFolder, DIFF_CONTEXT, FileDiff, FolderLogEntry,
	FolderPoint, FolderSecrets, Library, NodeError, PlaceChange, PlaceClash, PlaceConflict,
	PlaceMode, PlaceStatus, Resolution, Reverted, SaveId, SecretsState, ToClone, Updated, Written,
};
use serde_json::json;

use crate::escapes::{Printer, in_row};
use crate::output::{count, moment_text, print_json, short, shown};
use crate::{CliError, ColorWhen, Environment, Timings, absolute, current_dir, saves};
use nibkeep_node::pointer::{self, Settled};

/// The commands of places by commits, named as Git, Mercurial, Subversion, Fossil and Jujutsu
/// name theirs, so that whoever knows one of them knows these: each works in the place that
/// holds the current folder, unless it names a folder of the space.
#[derive(Debug, Subcommand)]
pub enum FolderCommand {
	/// Records what changed in the copy here as one revision.
	///
	/// It records what changed, or what changed at the paths given, with a message or without:
	/// new files, new versions, moves, deletions and executable bits; and the Git repositories
	/// in it, as your Git describes them: their remotes, with no credential, branch, and
	/// commit if pinned. New files need no adding first, and a file gone from one path and
	/// found with the same content at another moved. Every version is kept. A path to which a
	/// pull would bring something is refused until you pull, and one with a conflict until you
	/// settle it with nib resolve. A new file is secret if its name is one such as `.env` or a
	/// private key's, or a `.nibsecret` file names it, in Git's syntax for `.gitignore`: it is
	/// sealed for the secrets, whose passphrase this asks for, and stays secret for good. With
	/// --pin or --unpin, it records only that.
	#[command(visible_alias = "ci")]
	Commit {
		/// The files and folders to commit; without them, everything that changed.
		#[arg(conflicts_with_all = ["pin", "unpin"])]
		paths: Vec<PathBuf>,
		/// Commits everything that changed, as without paths: Git's -a.
		#[arg(short, long, conflicts_with = "paths")]
		all: bool,
		/// Commits only the change of this folder itself, as its new name, and nothing of what
		/// is in it.
		#[arg(long, value_name = "FOLDER", conflicts_with = "all")]
		alone: Vec<PathBuf>,
		/// The revision's message.
		#[arg(short, long)]
		message: Option<String>,
		/// Records copies edited from a version this device does not know, as after its index
		/// was lost, and the deletion of every file of a copy that holds none.
		#[arg(long)]
		force: bool,
		/// Takes in this new file as a secret file, though no name or .nibsecret makes it
		/// one; or makes this committed file secret: a new secret file, and its old versions
		/// purged everywhere once you agree.
		#[arg(long, value_name = "PATH")]
		secret: Vec<PathBuf>,
		/// Takes in this new file as an ordinary file, though it would be secret.
		#[arg(long, value_name = "PATH")]
		ordinary: Vec<PathBuf>,
		/// Commits the rest where a secret file's change waits for the secrets, as on a
		/// device that does not hold them.
		#[arg(long)]
		leave_secrets: bool,
		/// Pins the Git repository in this folder at the commit it has checked out, as a
		/// revision of its own: nib clone then takes it at that commit, and commits keep it as
		/// Git says it is.
		#[arg(
			long,
			value_name = "FOLDER",
			conflicts_with_all = ["all", "alone", "message", "force", "secret", "ordinary", "leave_secrets", "unpin"]
		)]
		pin: Option<PathBuf>,
		/// Takes away the pin of the Git repository in this folder, as a revision of its own:
		/// clones then take the branch as its remote has it.
		#[arg(
			long,
			value_name = "FOLDER",
			conflicts_with_all = ["all", "alone", "message", "force", "secret", "ordinary", "leave_secrets"]
		)]
		unpin: Option<PathBuf>,
	},
	/// Moves a file or a folder, on the disk and in the space at once.
	///
	/// A folder moves with everything in it, as a revision of its own: its history follows it.
	/// Nothing is moved onto what is there, out of the copy here, or into `.nib` or a `.git`.
	#[command(visible_alias = "rename")]
	Mv {
		/// Where it is.
		from: PathBuf,
		/// Where it goes.
		to: PathBuf,
	},
	/// Deletes files from the copy here, for the next commit.
	///
	/// It deletes the files at the paths given, or in the folders given, and the folders they
	/// leave empty: the next commit records them as deleted. One with edits not committed
	/// stays, unless --force, and so do files that the space does not hold. It records
	/// nothing. What --force deletes is kept as a save on this device first, which nib log
	/// --saves lists and nib restore brings back.
	#[command(visible_alias = "remove")]
	Rm {
		/// The files and folders.
		#[arg(required = true)]
		paths: Vec<PathBuf>,
		/// Takes folders, as Git's -r; they are taken without it too.
		#[arg(short, long)]
		recursive: bool,
		/// Deletes copies with edits not committed too, and new files that you name.
		#[arg(short, long)]
		force: bool,
	},
	/// Lists the changes to the folder, or to one file, newest first.
	///
	/// The changes to the file at the path given are followed across its moves: when each
	/// was made, by whom, and its revision's message. A change made otherwise, such as with
	/// nib edit, is listed without one. Of a Git repository it lists the changes to what the
	/// space records of it, and none of its own commits, which git log lists. With --saves, it
	/// lists what programs saved between versions instead, as this device kept it.
	Log {
		/// The file, link or Git repository, as the space names it now.
		path: Option<PathBuf>,
		/// The folder of the space, by its path there, its name or its ID, instead of the one
		/// here; the path is then the folder's.
		#[arg(long, value_name = "FOLDER")]
		folder: Option<String>,
		/// Lists instead what programs saved in the folder, or at the path, between versions:
		/// each save that nib found as it looked, under a name such as `save:12`, which nib
		/// show, diff, restore and purge take. This device keeps them, encrypted, the oldest
		/// for as long as there is room; those of what no commit holds yet stay, and your other
		/// devices have them too, the last of each file, as they sync. What they told this one
		/// is listed with the device, such as `save:12@laptop`.
		#[arg(long)]
		saves: bool,
	},
	/// Shows how the copy here differs from the space, or two revisions.
	///
	/// It shows what a commit would record, with the lines of text that changed. With a
	/// revision, how the folder differs from it to now; with two, from the first to the
	/// second, as their authors had the folder. With paths after the revisions, as git diff
	/// takes them, only the files at or under them. A secret file shows only that it changed,
	/// unless --secrets asks for its lines. Of a Git repository it shows what the space
	/// records: its remotes, its branch and the commit it is pinned at. What one revision
	/// changed, nib show shows. A save, such as `save:12`, is compared with its file as it is
	/// now, or with a second save.
	Diff {
		/// Up to two revisions to compare, then paths: the first that is no revision of the
		/// folder begins the paths.
		#[arg(value_name = "REVISION_OR_PATH", conflicts_with_all = ["since", "until"])]
		given: Vec<String>,
		/// Paths only, after --, as with --from and --to.
		#[arg(last = true, value_name = "PATH")]
		paths: Vec<PathBuf>,
		/// The revision to compare from, as Mercurial, Fossil and Jujutsu name it.
		#[arg(long = "from", id = "since", value_name = "REVISION")]
		since: Option<String>,
		/// The revision to compare to, with --from.
		#[arg(long = "to", id = "until", value_name = "REVISION", requires = "since")]
		until: Option<String>,
		/// The folder of the space, by its path there, its name or its ID, instead of the one
		/// here.
		#[arg(long, value_name = "FOLDER")]
		folder: Option<String>,
		/// Shows the lines of secret files too, asking for the secrets' passphrase.
		#[arg(long)]
		secrets: bool,
		/// How many unchanged lines to show around each change, as Git and Mercurial take
		/// it: 3 unless given, 0 for the changed lines alone.
		#[arg(short = 'U', long, value_name = "LINES")]
		unified: Option<usize>,
		/// When to color the lines, as Git does: auto, on a terminal that shows colors
		/// unless `NO_COLOR` is set; always, as for a pager, and alone; or never.
		#[arg(
			long,
			value_name = "WHEN",
			num_args = 0..=1,
			require_equals = true,
			default_value = "auto",
			default_missing_value = "always"
		)]
		color: ColorWhen,
	},
	/// Names the revision and author that last changed each line.
	///
	/// For each line of the file at the path given, it follows every version the file had,
	/// wherever it was then.
	#[command(visible_alias = "annotate")]
	Blame {
		/// The file, as the space names it now.
		path: PathBuf,
		/// The folder of the space, by its path there, its name or its ID, instead of the one
		/// here; the path is then the folder's.
		#[arg(long, value_name = "FOLDER")]
		folder: Option<String>,
		/// Blames a secret file too, asking for the secrets' passphrase.
		#[arg(long)]
		secrets: bool,
	},
	/// Writes a file into the copy here as it was, or as the space has it.
	///
	/// It writes the file at the path given, or what is in the folder, as it was at a
	/// revision or as of a moment; without either, as the space has it, a file deleted
	/// from the space too. Edits not committed there are kept first, as a save on this device,
	/// or beside the file as NAME.orig if there is no room for one. A folder that you moved or
	/// renamed here goes back too, with what is in it, if you name it as the space does. A save
	/// that this device kept, such as `save:12`, as nib log --saves names it, goes back where
	/// its file is now; one of another device, such as `save:12@laptop`, goes into the copy
	/// here. It records nothing: commit what it wrote once you checked it.
	Restore {
		/// The file or folder, as the space named it then; or a save.
		path: PathBuf,
		/// The revision whose author's folder to take it from, or the save.
		#[arg(short = 'r', long, value_name = "REVISION", conflicts_with = "as_of")]
		at: Option<String>,
		/// The moment as of which the library recorded it: a day, which means its end, or a
		/// moment, such as 2026-10-10T20:00, in local time unless it gives its offset.
		#[arg(long, value_name = "WHEN", value_parser = crate::parse_moment)]
		as_of: Option<crate::Moment>,
	},
	/// Writes into the copy here what undoes a revision.
	///
	/// It writes that only, as Git's revert and Mercurial's backout do: each file it
	/// changed goes back to its version before it, merged three ways with what later
	/// revisions changed; files it moved go back, files it deleted come back, and files it
	/// added go. Where later edits clash, text gets Git's conflict markers, and other files
	/// the version from before beside them. It records nothing: commit what it wrote once
	/// you checked it.
	#[command(visible_alias = "backout")]
	Revert {
		/// The revision, by its ID or the start of it.
		revision: String,
	},
	/// Settles a conflict that a pull or a revert left in the copy here.
	///
	/// It takes the file at the path given, or the conflicts in the folder, as your copy holds
	/// it now, deleted if it is not there; or with --mine or --theirs, writes your side or the
	/// other one into the copy, with what merged cleanly of both. --theirs-as keeps yours and
	/// writes the other side under another name, as a new file. A file that still holds
	/// conflict markers is refused, unless --force. It records nothing: where versions in the
	/// space clashed, as when devices committed apart, the next commit records what the copy
	/// holds, whatever that is, and settles them for every device.
	Resolve {
		/// The files and folders.
		#[arg(required = true)]
		paths: Vec<PathBuf>,
		/// Your side.
		#[arg(long, conflicts_with_all = ["theirs", "theirs_as"])]
		mine: bool,
		/// The other side.
		#[arg(long, conflicts_with = "theirs_as")]
		theirs: bool,
		/// Your side at the path, and the other side under this name.
		#[arg(long, value_name = "NAME")]
		theirs_as: Option<PathBuf>,
		/// Takes a file that still holds conflict markers as it is.
		#[arg(short, long, conflicts_with_all = ["mine", "theirs", "theirs_as"])]
		force: bool,
	},
	/// Writes a folder of the space here, as it is or as it was.
	///
	/// By default into a folder of its name in the current folder: as it is, which becomes
	/// this device's copy of it, as on a device that joined the library, with its Git
	/// repositories cloned once you agree; or with --at or --as-of, into an empty or new
	/// folder, a picture of the past, which is no copy to commit from. Where no space here
	/// holds the folder and one of yours has not arrived yet, as on a device that has just
	/// joined your library, it syncs first, as nib pull does.
	///
	/// A copy goes into a folder that holds files too, and replaces none of them: a file that
	/// holds the space's version counts as written, one that holds an older version is brought
	/// up to date by nib pull, and one that holds anything else stays, as an edit, which
	/// nib commit records and nib restore replaces with the space's version. The Git
	/// repositories there stay as they are, and what the space does not have, the next commit
	/// takes in, unless a `.nibignore` file leaves it out.
	Clone {
		/// The folder of the space, by its path there, such as `Work/Site`, its name or its ID;
		/// or a whole space, by its name or its ID.
		folder: String,
		/// Where to: without it, a folder of its name in the current folder.
		#[arg(value_name = "PATH")]
		into: Option<PathBuf>,
		/// The revision whose author's folder to write.
		#[arg(short = 'r', long, value_name = "REVISION", conflicts_with = "as_of")]
		at: Option<String>,
		/// The moment as of which the library recorded the folder to write.
		#[arg(long, value_name = "WHEN", value_parser = crate::parse_moment)]
		as_of: Option<crate::Moment>,
		/// Clones the folder's Git repositories without asking.
		#[arg(long, conflicts_with = "no_clone")]
		clone: bool,
		/// Clones no Git repository, and lists those it would.
		#[arg(long)]
		no_clone: bool,
		/// Makes the copy a live folder, as nib mode live does.
		#[arg(long, conflicts_with_all = ["at", "as_of"])]
		live: bool,
	},
	/// Shows or sets how the folder here keeps in step with the space.
	///
	/// By commits, as nib init and nib clone make it: nib commit records what you changed, and
	/// nib pull writes what your other devices committed. Live: what you save is recorded by
	/// itself, once the file rests, and what your other devices record is written as it
	/// arrives, while a program syncs this library, such as nibsync from login. Files changed
	/// apart are both kept there, one under another name. It is a setting of this device
	/// alone: the folder may be live here, and by commits on another. Without a mode, it shows
	/// the one it has.
	Mode {
		/// The mode to set.
		mode: Option<ModeArg>,
	},
}

/// How a folder keeps in step with its space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ModeArg {
	/// By itself: what is saved is recorded, and what arrives is written.
	Live,
	/// By nib commit and nib pull.
	Commits,
}

/// Whether to clone: yes or no as the person said with --clone or --no-clone, or ask.
fn clone_choice(clone: bool, no_clone: bool) -> Option<bool> {
	match (clone, no_clone) {
		(true, _) => Some(true),
		(_, true) => Some(false),
		_ => None,
	}
}

/// What became of a Git repository that a folder records and its copy here does not hold.
#[derive(Debug)]
enum Cloning {
	/// Cloned.
	Cloned,
	/// Not cloned, as the person did not agree.
	NotAgreed,
	/// Refused, with why.
	Refused(String),
	/// Failed, with what was said.
	Failed(String),
}

/// Lists the Git repositories that the copy of `folder` here does not hold, and clones those
/// the engine allows once the person agrees, or as --clone or --no-clone said; never for a
/// program that reads --json, unless --clone.
fn clone_step<E: Environment>(
	library: &Library,
	folder: EntityId,
	choice: Option<bool>,
	json: bool,
	environment: &mut E,
) -> Result<Vec<(ToClone, Cloning)>, CliError> {
	let space = library.default_space();
	let to_clone = library.repositories_to_clone(space, folder)?;
	let allowed: Vec<&ToClone> = to_clone
		.iter()
		.filter(|repository| repository.refused.is_none())
		.collect();
	let agreed = match choice {
		Some(choice) => choice,
		None if json || allowed.is_empty() => false,
		None => {
			use std::fmt::Write as _;
			let mut question =
				String::from("Clone these Git repositories, with your Git and its credentials?\n");
			for repository in &allowed {
				let _ = writeln!(
					question,
					"  {} from {} ({}), recorded by {}",
					shown(&repository.path),
					shown(&repository.address),
					shown(&repository.remote),
					shown(&repository.recorded_by)
				);
				for (name, address) in &repository.others {
					let _ = writeln!(
						question,
						"    and the remote {} at {}",
						shown(name),
						shown(address)
					);
				}
			}
			question.push_str("[y/N] ");
			environment
				.ask(&question)?
				.is_some_and(|answer| matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
		}
	};
	let mut results = Vec::with_capacity(to_clone.len());
	for repository in to_clone {
		let outcome = if let Some(why) = &repository.refused {
			Cloning::Refused(why.clone())
		} else if !agreed {
			Cloning::NotAgreed
		} else {
			let git = Git::from_template(&environment.git());
			match git.clone_recorded(library, (space, folder), &repository) {
				Ok(()) => Cloning::Cloned,
				Err(why) => Cloning::Failed(why),
			}
		};
		results.push((repository, outcome));
	}
	Ok(results)
}

/// The results of cloning, for --json.
fn clones_json(clones: &[(ToClone, Cloning)]) -> Vec<serde_json::Value> {
	clones
		.iter()
		.map(|(repository, outcome)| {
			let (state, why) = match outcome {
				Cloning::Cloned => ("cloned", None),
				Cloning::NotAgreed => ("to clone", None),
				Cloning::Refused(why) => ("refused", Some(why.as_str())),
				Cloning::Failed(why) => ("failed", Some(why.as_str())),
			};
			json!({
				"path": repository.path,
				"remote": repository.remote,
				"address": repository.address,
				"recorded_by": repository.recorded_by,
				"state": state,
				"why": why,
			})
		})
		.collect()
}

/// Prints the results of cloning, one a line.
fn clones_text(clones: &[(ToClone, Cloning)], output: &mut dyn Write) -> Result<(), CliError> {
	for (repository, outcome) in clones {
		let path = shown(&repository.path);
		let from = format!(
			"from {} ({}), recorded by {}",
			shown(&repository.address),
			shown(&repository.remote),
			shown(&repository.recorded_by)
		);
		match outcome {
			Cloning::Cloned => writeln!(output, "cloned    {path}, {from}")?,
			Cloning::NotAgreed => writeln!(
				output,
				"to clone  {path}, {from}: nib pull --clone clones it"
			)?,
			Cloning::Refused(why) => writeln!(output, "not cloned {path}: {}", shown(why))?,
			Cloning::Failed(why) => writeln!(output, "could not clone {path}: {}", shown(why))?,
		}
	}
	Ok(())
}

/// What a status says of the Git repositories in a folder's copy: what a commit would record
/// of them, and the work that only this computer holds, by path.
#[derive(Debug, Default)]
struct Repositories {
	changes: Vec<PlaceChange>,
	work: Vec<(String, Vec<String>)>,
}

/// Reads with Git what the repositories that a status found hold, against the space.
fn repositories_here<E: Environment>(
	library: &Library,
	(folder, root): (EntityId, &Path),
	status: &PlaceStatus,
	environment: &E,
) -> Result<Repositories, CliError> {
	let space = library.default_space();
	let git = Git::from_template(&environment.git());
	let described = git.describe(root, &status.repositories);
	// Also where none is found: one that the copy held may be gone.
	let changes = library.repository_changes(space, folder, (&status.repositories, &described))?;
	if status.repositories.is_empty() {
		return Ok(Repositories {
			changes,
			work: Vec::new(),
		});
	}
	let pinned: std::collections::BTreeMap<String, String> = library
		.folder_repositories(space, folder)?
		.into_iter()
		.filter_map(|recorded| recorded.pinned.map(|pinned| (recorded.path, pinned)))
		.collect();
	let mut work = Vec::new();
	for path in &status.repositories {
		let found = git.work_only_here(&root.join(path), pinned.get(path).map(String::as_str));
		if !found.is_empty() {
			work.push((path.clone(), found));
		}
	}
	Ok(Repositories { changes, work })
}

/// Prints what a commit recorded, or would record, of Git repositories.
fn repositories_text(changes: &[PlaceChange], output: &mut dyn Write) -> Result<(), CliError> {
	for change in changes {
		let path = &shown(&change.path);
		match &change.change {
			Change::New => writeln!(output, "new       {path}, a Git repository")?,
			Change::Deleted => writeln!(output, "deleted   {path}, a Git repository")?,
			Change::Moved { from } => {
				writeln!(
					output,
					"moved     {path}, from {}, a Git repository",
					shown(from)
				)?;
			}
			_ => writeln!(
				output,
				"edited    {path}, a Git repository's remotes, branch or pinned commit"
			)?,
		}
	}
	Ok(())
}

/// Runs a command of folders, of the library in `library_folder`, in the space of the folder it
/// works on.
pub(crate) fn folder_command<E: Environment>(
	library: &mut Library,
	(library_folder, command): (&Path, &FolderCommand),
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	choose_folder_space(library, named_folder(command), environment)?;
	match command {
		FolderCommand::Commit {
			pin: Some(folder), ..
		} => pin_command(library, (folder, false), json, environment, output),
		FolderCommand::Commit {
			unpin: Some(folder),
			..
		} => pin_command(library, (folder, true), json, environment, output),
		commit @ FolderCommand::Commit { .. } => {
			commit_command(library, commit, json, (environment, timings), output)
		}
		FolderCommand::Mv { from, to } => {
			let (folder, root) = folder_here(library, environment)?;
			let from = nibkeep_node::path_in_place(&root, &absolute(from, environment)?)?;
			let to = nibkeep_node::path_in_place(&root, &absolute(to, environment)?)?;
			let now = environment.now();
			let space = library.default_space();
			let moved =
				library.move_in_folder(space, folder.id, (&from, &to), now, environment.rng())?;
			if json {
				return committed_output((&moved, &0), json, output);
			}
			let revision = moved.revision.map_or_else(String::new, |revision| {
				format!(", as revision {}", short(revision))
			});
			writeln!(output, "Moved {from} to {to}{revision}")?;
			Ok(())
		}
		FolderCommand::Rm { paths, force, .. } => {
			rm_command(library, (paths, *force), json, environment, output)
		}
		resolve @ FolderCommand::Resolve { .. } => {
			resolve_command(library, resolve, json, (environment, timings), output)
		}
		FolderCommand::Mode { mode } => mode_command(library, *mode, json, environment, output),
		read @ (FolderCommand::Log { .. }
		| FolderCommand::Diff { .. }
		| FolderCommand::Blame { .. }) => {
			read_command(library, read, json, (environment, timings), output)
		}
		back => back_command(
			library,
			(library_folder, back),
			json,
			(environment, timings),
			output,
		),
	}
}

/// Runs `nib mode`: sets how the folder here keeps in step, if one is given, and says how it
/// does.
fn mode_command<E: Environment>(
	library: &mut Library,
	mode: Option<ModeArg>,
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let (folder, _) = folder_here(library, environment)?;
	let space = library.default_space();
	let mode = match mode {
		Some(mode) => {
			let mode = match mode {
				ModeArg::Live => PlaceMode::Live,
				ModeArg::Commits => PlaceMode::Commits,
			};
			let now = environment.now();
			library.set_place_mode(space, folder.id, mode, now, environment.rng())?;
			mode
		}
		None => library.place_mode(space, folder.id)?,
	};
	let program = syncs_for_all(library);
	if json {
		return print_json(
			&json!({
				"folder": folder.id.to_string(),
				"mode": mode.code(),
				"synced_by": program,
			}),
			output,
		);
	}
	mode_text(mode, program.as_deref(), output)
}

/// The program that syncs the library for all now, which keeps its live folders in step.
fn syncs_for_all(library: &Library) -> Option<String> {
	let records = library.sync_records(crate::UnwrapErr(crate::SysRng)).ok()?;
	Some(records.holder().ok()??.program)
}

/// Says how a folder keeps in step, and whether anything does it now.
fn mode_text(
	mode: PlaceMode,
	program: Option<&str>,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	match (mode, program) {
		(PlaceMode::Commits, _) => writeln!(
			output,
			"By commits: nib commit records what you change here, and nib pull writes what your other devices committed"
		)?,
		(PlaceMode::Live, Some(program)) => writeln!(
			output,
			"Live: {program} records what you save here, and writes what your other devices record"
		)?,
		(PlaceMode::Live, None) => writeln!(
			output,
			"Live, but no program syncs this library now, so nothing is recorded or written: nib sync --at-login on has one do it from every login"
		)?,
		(PlaceMode::OnDemand, Some(program)) => writeln!(
			output,
			"On demand: {program} records what you save here, and shows what your other devices record, which takes no space until you open it"
		)?,
		(PlaceMode::OnDemand, None) => writeln!(
			output,
			"On demand, but no program syncs this library now, so nothing is recorded or shown: nib sync --at-login on has one do it from every login"
		)?,
	}
	Ok(())
}

/// Runs `nib status --secrets`: lists the folder's secret files, and its ordinary files that
/// look secret.
pub(crate) fn secrets_command<E: Environment>(
	library: &mut Library,
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	choose_folder_space(library, None, environment)?;
	let (folder, _) = folder_here(library, environment)?;
	let listed = library.folder_secrets(library.default_space(), folder.id)?;
	secrets_output(&listed, json, output)
}

/// What `nib init` in a library is given.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Start<'a> {
	/// The folder on the disk; without it, the current one.
	pub(crate) at: Option<&'a Path>,
	/// The folder of a space to put it in; without it, the top of the space chosen.
	pub(crate) home: Option<&'a str>,
	/// The first revision's message.
	pub(crate) message: Option<&'a str>,
	/// Whether not to ask.
	pub(crate) yes: bool,
	/// Whether the folder is to be live.
	pub(crate) live: bool,
}

/// Runs `nib init` in the library in `library_folder`: makes the folder given, or the current
/// one, a place by commits, once the person agrees, unless `yes`.
pub(crate) fn init_command<E: Environment>(
	library: &mut Library,
	(library_folder, start): (&Path, Start<'_>),
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let folder = match start.at {
		Some(folder) => absolute(folder, environment)?,
		None => current_dir(environment)?,
	};
	if rewrite_pointer(
		library,
		(library_folder, &folder),
		json,
		environment,
		output,
	)? {
		return Ok(());
	}
	start_command(
		library,
		(library_folder, &folder, start),
		json,
		(environment, timings),
		output,
	)
}

/// Settles the `.nib` file of the place `folder`, if it is one already, and says so: writes it
/// again if commands there need it to find the library in `library_folder` and it does not
/// name it, as after a crash, or after the library's folder moved; or takes away one that they
/// do not need, which would take them over, as one copied there with the folder. Whether it
/// did either.
fn rewrite_pointer<E: Environment>(
	library: &Library,
	(library_folder, at): (&Path, &Path),
	json: bool,
	environment: &E,
	output: &mut dyn Write,
) -> Result<bool, CliError> {
	let Ok(root) = nibkeep_node::resolved_path(at) else {
		return Ok(false);
	};
	let Some((space, folder)) = pointer::place_rooted_at(library, &root)? else {
		return Ok(false);
	};
	let ceiling = environment.ceiling();
	if pointer::needed(&root, library_folder, ceiling.as_deref())
		&& pointer::names(&root, library_folder)
	{
		return Ok(false);
	}
	let settled = pointer::settle(&root, library_folder, ceiling.as_deref())?;
	if settled == Settled::Nothing {
		return Ok(false);
	}
	if json {
		// As a folder that starts prints, with nothing committed.
		let (written, taken_away) = pointer_json(&settled);
		print_json(
			&json!({
				"folder": folder.id.to_string(),
				"root": root.display().to_string(),
				"revision": null,
				"parts": 0,
				"changes": [],
				"repositories": [],
				"secret": [],
				"pointer": written,
				"pointer_taken_away": taken_away,
			}),
			output,
		)?;
		return Ok(true);
	}
	let name = library
		.folder_name(space, folder.id)?
		.unwrap_or_else(|| short(folder.id));
	if matches!(settled, Settled::Written(_)) {
		writeln!(
			output,
			"Wrote .nib again into {}, which holds the folder {name}, {TELLS}",
			root.display()
		)?;
	} else {
		writeln!(
			output,
			"Took away .nib from {}, which holds the folder {name}, {NEEDLESS}",
			root.display()
		)?;
	}
	Ok(true)
}

/// What the `.nib` file in a place outside the library's folder is for.
const TELLS: &str = "which tells nib there which library to use";

/// Why a place inside the library's folder keeps no `.nib` file.
const NEEDLESS: &str = "where nib finds the library without it";

/// Settles the `.nib` file of the place `root`, as commands there need it to find the library
/// in `library_folder` ([`pointer::settle`]).
fn settle_pointer<E: Environment>(
	root: &Path,
	library_folder: &Path,
	environment: &E,
) -> Result<Settled, CliError> {
	let ceiling = environment.ceiling();
	Ok(pointer::settle(root, library_folder, ceiling.as_deref())?)
}

/// The `.nib` file written, and the one taken away, for programs.
fn pointer_json(settled: &Settled) -> (Option<String>, Option<String>) {
	match settled {
		Settled::Written(file) => (Some(file.display().to_string()), None),
		Settled::TakenAway(file) => (None, Some(file.display().to_string())),
		Settled::Nothing => (None, None),
	}
}

/// Prints what it did with the `.nib` file of a place.
fn pointer_text(settled: &Settled, output: &mut dyn Write) -> Result<(), CliError> {
	match settled {
		Settled::Written(_) => writeln!(output, "Wrote .nib into it, {TELLS}")?,
		Settled::TakenAway(_) => {
			writeln!(output, "Took away .nib from it, {NEEDLESS}")?;
		}
		Settled::Nothing => {}
	}
	Ok(())
}

/// Whether the current folder is in a place on this device, of the space chosen, or
/// else of any space, which it chooses.
pub(crate) fn in_place_here<E: Environment>(
	library: &mut Library,
	environment: &E,
) -> Result<bool, CliError> {
	// A current folder that is gone, as when --library names the library, is in no place.
	let Ok(here) = current_dir(environment) else {
		return Ok(false);
	};
	choose_folder_space(library, None, environment)?;
	Ok(library
		.place_at(library.default_space(), &here)?
		.is_some_and(|folder| folder.root.is_some()))
}

/// Runs `nib status` in a place: what changed in its copy here, and in the folder
/// elsewhere.
pub(crate) fn status_command<E: Environment>(
	library: &mut Library,
	listing: Listing,
	json: bool,
	environment: &E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	choose_folder_space(library, None, environment)?;
	let (folder, root) = folder_here(library, environment)?;
	let space = library.default_space();
	let mut status = if listing.ignored {
		library.place_status_ignored(space, folder.id)?
	} else {
		library.place_status(space, folder.id)?
	};
	if !listing.clean {
		status.clean.clear();
	}
	let repositories = repositories_here(library, (folder.id, &root), &status, environment)?;
	status_output((&status, &repositories), (listing, json), output)?;
	if status.mode.is_live() && !json {
		mode_text(status.mode, syncs_for_all(library).as_deref(), output)?;
	}
	Ok(())
}

/// What `nib status` lists besides what changed: the files that did not, and what
/// `.nibignore` files leave out.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Listing {
	/// The folder's files that did not change.
	pub(crate) clean: bool,
	/// What `.nibignore` files leave out.
	pub(crate) ignored: bool,
}

/// Rebases the copy of the folder here on the space, as `nib pull` does once it synced.
pub(crate) fn update_here<E: Environment>(
	library: &mut Library,
	(partial, clone, no_clone): (bool, bool, bool),
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	choose_folder_space(library, None, environment)?;
	let update = (partial, clone_choice(clone, no_clone));
	update_command(library, update, json, (environment, timings), output)
}

/// The folder that a command names, if it names one.
fn named_folder(command: &FolderCommand) -> Option<&str> {
	match command {
		FolderCommand::Clone { folder, .. } => Some(folder.as_str()),
		FolderCommand::Log { folder, .. }
		| FolderCommand::Diff { folder, .. }
		| FolderCommand::Blame { folder, .. } => folder.as_deref(),
		_ => None,
	}
}

/// Runs `nib rm`: deletes the copies of the folder's files at the paths given, for the next
/// commit to record.
fn rm_command<E: Environment>(
	library: &Library,
	(paths, force): (&[PathBuf], bool),
	json: bool,
	environment: &E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let (folder, root) = folder_here(library, environment)?;
	let mut in_folder = Vec::with_capacity(paths.len());
	for path in paths {
		in_folder.push(nibkeep_node::path_in_place(
			&root,
			&absolute(path, environment)?,
		)?);
	}
	let removed =
		library.remove_in_folder(library.default_space(), folder.id, &in_folder, force)?;
	let skipped = removed
		.skipped
		.iter()
		.map(|(path, why)| json!({ "path": path, "why": why }));
	if json {
		return print_json(
			&json!({
				"removed": removed.removed,
				"skipped": skipped.collect::<Vec<_>>(),
				"kept": kept_json(&removed.kept),
			}),
			output,
		);
	}
	for path in &removed.removed {
		let kept = removed.kept.iter().find(|(at, _)| at == path);
		match kept.map(|(_, save)| saves::name(*save)) {
			Some(save) => writeln!(output, "removed   {}, kept as {save}", shown(path))?,
			None => writeln!(output, "removed   {}", shown(path))?,
		}
	}
	for (path, why) in &removed.skipped {
		writeln!(output, "skipped   {}: {}", shown(path), shown(why))?;
	}
	writeln!(output, "Nothing is recorded: nib commit records it.")?;
	Ok(())
}

/// Runs `nib commit`: records what changed in the space's copy here, or at the paths
/// given; where a secret file's change needs the secrets, asks for their passphrase, or sets
/// them up, and commits again; then asks whether to purge the old versions of the files it
/// made secret.
fn commit_command<E: Environment>(
	library: &mut Library,
	command: &FolderCommand,
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let FolderCommand::Commit {
		paths,
		alone,
		message,
		force,
		secret,
		ordinary,
		leave_secrets,
		..
	} = command
	else {
		return Ok(());
	};
	let (folder, root) = folder_here(library, environment)?;
	let in_folder = |paths: &[PathBuf], environment: &E| -> Result<Vec<String>, CliError> {
		let mut in_folder = Vec::with_capacity(paths.len());
		for path in paths {
			let path = absolute(path, environment)?;
			in_folder.push(nibkeep_node::path_in_place(&root, &path)?);
		}
		Ok(in_folder)
	};
	let paths_in_folder = in_folder(paths, environment)?;
	let alone = in_folder(alone, environment)?;
	let secret = in_folder(secret, environment)?;
	let ordinary = in_folder(ordinary, environment)?;
	let space = library.default_space();
	// What Git says of the repositories that the commit finds, for it to record.
	let git = Git::from_template(&environment.git());
	let read = |found: &[String]| git.describe(&root, found);
	let mut commit = Commit::new(message.as_deref())
		.with_paths(paths_in_folder)
		.with_folders_alone(alone)
		.with_repositories_read_by(&read)
		.with_secret(secret)
		.with_ordinary(ordinary);
	if *force {
		commit = commit.with_force();
	}
	if *leave_secrets {
		commit = commit.leaving_secrets();
	}
	let now = environment.now();
	let committed = match library.commit_place(space, folder.id, &commit, now, environment.rng()) {
		Err(NodeError::SecretsNeeded(paths)) => {
			let refused = NodeError::SecretsNeeded(paths);
			secrets_for(library, (environment, timings), refused)?;
			let now = environment.now();
			library.commit_place(space, folder.id, &commit, now, environment.rng())?
		}
		committed => committed?,
	};
	let purged = purge_made_secret(library, &committed, json, environment)?;
	committed_output((&committed, &purged), json, output)
}

/// Rebases the copy here on the space, the secrets unlocked if a person is there to type
/// their passphrase, and writes what it held back once the person agrees; then clones the
/// Git repositories the copy lacks.
fn update_command<E: Environment>(
	library: &mut Library,
	(partial, cloning): (bool, Option<bool>),
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let (folder, _) = folder_here(library, environment)?;
	secrets_if_asked(library, folder.id, (environment, timings))?;
	let space = library.default_space();
	if partial {
		let now = environment.now();
		library.take_commits_in_part(space, folder.id, now, environment.rng())?;
	}
	let mut updated = library.update_place(space, folder.id)?;
	if !updated.held.is_empty() && !json {
		let question = format!(
			"Changes from other devices that could expose secrets: {}. Write them? [y/N] ",
			in_row(&updated.held.join(", "))
		);
		let agreed = environment
			.ask(&question)?
			.is_some_and(|answer| matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"));
		if agreed {
			let then = library.update_place_agreeing(space, folder.id)?;
			merge_updates(&mut updated, then);
		}
	}
	let clones = clone_step(library, folder.id, cloning, json, environment)?;
	updated_output((&updated, &clones), json, output)?;
	if !json {
		secrets_not_given_text(library, &updated.sealed, output)?;
	}
	Ok(())
}

/// Unlocks the secrets for a command that needs them, asking for their passphrase, or sets
/// them up with a passphrase of their own where the library has none; where nobody can type
/// one, as for a script or an AI agent, fails as `refused` says.
fn secrets_for<E: Environment>(
	library: &mut Library,
	(environment, timings): (&mut E, &mut Timings),
	refused: NodeError,
) -> Result<(), CliError> {
	match crate::unlock_secrets(library, true, environment, timings) {
		Ok(()) => Ok(()),
		Err(CliError::Io(_)) => Err(refused.into()),
		Err(error) => Err(error),
	}
}

/// Unlocks the secrets, if a person is there to type their passphrase, before a command
/// writes a folder that holds secret files: without them, it writes the rest. A device that
/// holds no secrets yet, as one that asked for them and was not given them, has none to
/// unlock, and is not asked.
fn secrets_if_asked<E: Environment>(
	library: &mut Library,
	folder: EntityId,
	(environment, timings): (&mut E, &mut Timings),
) -> Result<(), CliError> {
	let space = library.default_space();
	if !environment.can_ask()
		|| library.secrets_unlocked(space)
		|| library.secrets_protection()?.is_none()
		|| library.secrets_state()? != SecretsState::Here
		|| library.folder_secrets(space, folder)?.secret.is_empty()
	{
		return Ok(());
	}
	crate::unlock_secrets(library, false, environment, timings)
}

/// Says, where secret files were not written because this device holds no secrets yet, how
/// to get them: given on a device that holds them, if it asked, or else by asking.
fn secrets_not_given_text(
	library: &Library,
	sealed: &[String],
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if sealed.is_empty() {
		return Ok(());
	}
	let asked = match library.secrets_state()? {
		SecretsState::Asked => true,
		SecretsState::Elsewhere => false,
		SecretsState::Here | SecretsState::NotSetUp => return Ok(()),
	};
	crate::output::secrets_not_given(&library.replicas()?, asked, output)
}

/// Asks, for each ordinary file that a commit made secret, whether to purge its old
/// versions everywhere, for good: their contents that no other file holds. Without a
/// person to ask, nothing is purged. Returns how many contents were purged.
fn purge_made_secret<E: Environment>(
	library: &mut Library,
	committed: &Committed,
	json: bool,
	environment: &mut E,
) -> Result<usize, CliError> {
	let space = library.default_space();
	let mut purged = 0;
	for &file in &committed.made_secret {
		let made = library.would_purge_made_secret(space, file)?;
		if made.purged.is_empty() || json {
			continue;
		}
		let name = library.name(space, file)?.unwrap_or_else(|| short(file));
		let kept = if made.kept.is_empty() {
			String::new()
		} else {
			format!(
				"; {} that other files hold stay",
				count(made.kept.len(), "content", "contents")
			)
		};
		let question = format!(
			"The old versions of {} hold {} that the secrets did not protect{kept}. Purge them on every device, for good? [y/N] ",
			in_row(&name),
			count(made.purged.len(), "content", "contents"),
		);
		let agreed = environment
			.ask(&question)?
			.is_some_and(|answer| matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"));
		if agreed {
			let now = environment.now();
			purged += library
				.purge_made_secret(space, file, now, environment.rng())?
				.purged
				.len();
		}
	}
	Ok(purged)
}

/// Chooses the space of the folder that a command works on, where --space chose none: the
/// space of the folder it names, or else of the place that the current folder is in. A folder
/// goes into the space chosen, or else into the personal space.
fn choose_folder_space<E: Environment>(
	library: &mut Library,
	named: Option<&str>,
	environment: &E,
) -> Result<(), CliError> {
	if library.chosen_space().is_some() {
		return Ok(());
	}
	let space = if let Some(named) = named {
		Some(library.locate_folder(named)?.0)
	} else {
		let here = current_dir(environment)?;
		let mut found = None;
		for space in library.spaces() {
			if library.place_at(space, &here)?.is_some() {
				found = Some(space);
				break;
			}
		}
		found
	};
	if space.is_some() {
		library.choose_space(space)?;
	}
	Ok(())
}

/// Runs `nib commit --pin` or `--unpin`: pins the repository in a folder at the commit it has
/// checked out, or takes its pin away.
fn pin_command<E: Environment>(
	library: &mut Library,
	(path, unpin): (&Path, bool),
	json: bool,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let (folder, root) = folder_here(library, environment)?;
	let at = absolute(path, environment)?;
	let path = nibkeep_node::path_in_place(&root, &at)?;
	let commit = if unpin {
		None
	} else {
		Some(
			Git::from_template(&environment.git())
				.head(&at)
				.ok_or(CliError::NoGitCommit(at))?,
		)
	};
	let now = environment.now();
	let space = library.default_space();
	let pinned = library.pin_repository(
		space,
		folder.id,
		&path,
		commit.as_deref(),
		now,
		environment.rng(),
	)?;
	if json {
		return committed_output((&pinned, &0), json, output);
	}
	let revision = pinned.revision.map_or_else(
		|| ", as it was".to_owned(),
		|revision| format!(", as revision {}", short(revision)),
	);
	match commit {
		Some(commit) => writeln!(output, "Pinned {path} at {}{revision}", &commit[..12])?,
		None => writeln!(output, "Unpinned {path}{revision}")?,
	}
	Ok(())
}

/// Runs the commands that read a folder's history: log, diff and blame; outside every
/// place, with the folder named.
fn read_command<E: Environment>(
	library: &mut Library,
	command: &FolderCommand,
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	match command {
		FolderCommand::Log {
			path,
			folder,
			saves: of_saves,
		} => {
			let (folder, root) = named_or_here(library, folder.as_deref(), environment)?;
			let path = match path {
				Some(path) => Some(path_given(path, root.as_deref(), environment)?),
				None => None,
			};
			if *of_saves {
				let of = (library.default_space(), folder, path.as_deref());
				return saves::list(library, of, json, &environment.time_zone(), output);
			}
			let log = library.folder_log(library.default_space(), folder, path.as_deref())?;
			log_output(&log, json, &environment.time_zone(), output)
		}
		diff @ FolderCommand::Diff { .. } => {
			diff_command(library, diff, json, (environment, timings), output)
		}
		FolderCommand::Blame {
			path,
			folder,
			secrets,
		} => {
			let (folder, root) = named_or_here(library, folder.as_deref(), environment)?;
			let path = path_given(path, root.as_deref(), environment)?;
			let space = library.default_space();
			if *secrets && !library.secrets_unlocked(space) {
				secrets_for(library, (environment, timings), NodeError::SecretsLocked)?;
			}
			let blame = library.folder_blame_with(space, folder, &path, *secrets)?;
			blame_output(&blame, json, &environment.time_zone(), output)
		}
		_ => Ok(()),
	}
}

/// Runs `nib diff`: how the folder here, or one named, differs from the space or between two
/// revisions, or how a save differs.
fn diff_command<E: Environment>(
	library: &mut Library,
	command: &FolderCommand,
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	let FolderCommand::Diff {
		given,
		paths,
		since,
		until,
		folder,
		secrets,
		unified,
		color,
	} = command
	else {
		return Ok(());
	};
	let mut points: Vec<String> = [since, until].into_iter().flatten().cloned().collect();
	points.extend(given.iter().cloned());
	if let Some(save) = points.first().and_then(|first| saves::named(first)) {
		if !paths.is_empty() {
			return Err(CliError::DiffOfSaves);
		}
		let shown = (*secrets, unified.unwrap_or(DIFF_CONTEXT));
		let printed = (color.colors(environment), json);
		let asking = (environment, timings);
		return saves::diff(
			library,
			asking,
			(&save, &points[1..]),
			shown,
			printed,
			output,
		);
	}
	let (folder, root) = named_or_here(library, folder.as_deref(), environment)?;
	let space = library.default_space();
	if *secrets && !library.secrets_unlocked(space) {
		secrets_for(library, (environment, timings), NodeError::SecretsLocked)?;
	}
	let mut revisions = Vec::new();
	for named in [since, until].into_iter().flatten() {
		revisions.push(revision_of(library, (space, folder), named)??);
	}
	let mut rest = given.as_slice();
	while let Some((named, after)) = rest.split_first()
		&& let Ok(revision) = revision_of(library, (space, folder), named)?
	{
		if revisions.len() == 2 {
			return Err(CliError::DiffTakesTwoRevisions);
		}
		revisions.push(revision);
		rest = after;
	}
	let between = match revisions[..] {
		[] => None,
		[from] => Some((FolderPoint::Revision(from), FolderPoint::Now)),
		[from, to, ..] => Some((FolderPoint::Revision(from), FolderPoint::Revision(to))),
	};
	let shown = (*secrets, unified.unwrap_or(DIFF_CONTEXT));
	let mut diffs = match (between, &root) {
		(None, Some(root)) => {
			copy_diff(library, (folder, root), shown, (rest, paths), environment)?
		}
		_ => library.folder_diff_with_context(space, folder, between, shown)?,
	};
	if !rest.is_empty() || !paths.is_empty() {
		let mut chosen = Vec::new();
		for path in paths {
			chosen.push(path_given(path, root.as_deref(), environment)?);
		}
		let entries = library.folder_entries(space, folder)?;
		let repositories = library.folder_repositories(space, folder)?;
		for named in rest {
			let path = path_given(Path::new(named), root.as_deref(), environment)?;
			let on_disk = root.is_some()
				&& fs::symlink_metadata(absolute(Path::new(named), environment)?).is_ok();
			if !on_disk
				&& !entries.iter().any(|entry| at_or_under(&entry.path, &path))
				&& !repositories.iter().any(|one| at_or_under(&one.path, &path))
				&& !diffs.iter().any(|diff| diff_at_or_under(diff, &path))
			{
				return Err(match revision_of(library, (space, folder), named)? {
					Err(ambiguous @ NodeError::Ambiguous { .. }) => ambiguous.into(),
					_ => CliError::NoRevisionOrPath(named.clone()),
				});
			}
			chosen.push(path);
		}
		diffs.retain(|diff| chosen.iter().any(|path| diff_at_or_under(diff, path)));
	}
	if json {
		return print_json(&diff_json(&diffs), output);
	}
	diff_text(&diffs, color.colors(environment), output)
}

/// Runs the commands that write a folder, or into its copy: update, restore, revert and
/// clone, of the library in `library_folder`.
fn back_command<E: Environment>(
	library: &mut Library,
	(library_folder, command): (&Path, &FolderCommand),
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	match command {
		FolderCommand::Restore { path, at, as_of } => {
			let save = saves::named(&path.to_string_lossy());
			if let Some(save) = save.filter(|_| at.is_none() && as_of.is_none()) {
				let save = saves::find(library, &save)?;
				saves::unlock_for(library, &[&save], (environment, timings))?;
				return restore_save(library, &save, json, output);
			}
			let (folder, root) = folder_here(library, environment)?;
			if let Some(save) = at.as_deref().and_then(saves::named) {
				let save = saves::find(library, &save)?;
				let path = nibkeep_node::path_in_place(&root, &absolute(path, environment)?)?;
				if !is_of(library, &save, (folder.id, &path))? {
					let name = saves::Devices::of(library)?.name(&save);
					return Err(CliError::SaveOfAnother(name, save.path));
				}
				saves::unlock_for(library, &[&save], (environment, timings))?;
				return restore_save(library, &save, json, output);
			}
			secrets_if_asked(library, folder.id, (environment, timings))?;
			let path = nibkeep_node::path_in_place(&root, &absolute(path, environment)?)?;
			let point = point_given(library, (at.as_deref(), *as_of), environment)?;
			let written =
				library.restore_in_folder(library.default_space(), folder.id, &path, point)?;
			written_output(&written, "restored ", json, output)?;
			if !json {
				writeln!(
					output,
					"Nothing is recorded: nib commit records what you keep."
				)?;
			}
			Ok(())
		}
		FolderCommand::Revert { revision } => {
			let (folder, _) = folder_here(library, environment)?;
			secrets_if_asked(library, folder.id, (environment, timings))?;
			let reverted = library
				.locate(revision)
				.and_then(|(space, found)| library.revert_in_folder(space, folder.id, found));
			match reverted {
				Ok(reverted) => reverted_output(&reverted, json, output),
				// A path, as the revert of Mercurial, Subversion and Fossil takes, is for
				// restore.
				Err(_)
					if fs::symlink_metadata(absolute(Path::new(revision), environment)?)
						.is_ok() =>
				{
					Err(CliError::RevertTakesRevision(revision.clone()))
				}
				Err(error) => Err(error.into()),
			}
		}
		clone @ FolderCommand::Clone { .. } => clone_command(
			library,
			(library_folder, clone),
			json,
			(environment, timings),
			output,
		),
		_ => Ok(()),
	}
}

/// Whether a save is of the file at `path` in the folder's place here.
fn is_of(
	library: &Library,
	save: &nibkeep_node::Save,
	(folder, path): (EntityId, &str),
) -> Result<bool, CliError> {
	if save.folder != folder {
		return Ok(false);
	}
	if save.path == path {
		return Ok(true);
	}
	let entries = library.folder_entries(save.space, folder)?;
	Ok(entries.iter().any(|entry| {
		entry.path == path && save.entity.is_some_and(|entity| entity == entry.entity)
	}))
}

/// Writes a save back into the place it is of.
fn restore_save(
	library: &Library,
	save: &nibkeep_node::Save,
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let written = library.saves()?.restore(save)?;
	let is_there = written.written.is_empty() && written.skipped.is_empty();
	if is_there && !json {
		let name = saves::Devices::of(library)?.name(save);
		writeln!(output, "{} is as {name} already", shown(&save.path))?;
		return Ok(());
	}
	written_output(&written, "restored ", json, output)?;
	if !json {
		writeln!(
			output,
			"Nothing is recorded: nib commit records what you keep."
		)?;
	}
	Ok(())
}

/// Runs `nib clone`: writes a folder of the space, as this device's copy of it, or as a
/// picture of the past. A copy names the library in `library_folder`, where commands in it
/// would not find it otherwise.
fn clone_command<E: Environment>(
	library: &mut Library,
	(library_folder, command): (&Path, &FolderCommand),
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let FolderCommand::Clone {
		folder,
		into,
		at,
		as_of,
		clone,
		no_clone,
		live,
	} = command
	else {
		return Ok(());
	};
	let (space, folder) = library.locate_folder(folder)?;
	secrets_if_asked(library, folder, (environment, timings))?;
	let into = match into {
		Some(into) => absolute(into, environment)?,
		None => current_dir(environment)?.join(folder_named_after(library, space, folder)?),
	};
	let point = point_given(library, (at.as_deref(), *as_of), environment)?;
	let now = environment.now();
	let written = library.write_folder(space, folder, &into, point, now, environment.rng())?;
	// A picture of the past clones nothing, and is no place; this device's copy
	// clones what the person agrees.
	let (clones, settled) = if point == FolderPoint::Now {
		let root = nibkeep_node::resolved_path(&into)?;
		let settled = settle_pointer(&root, library_folder, environment)?;
		let clones = clone_step(
			library,
			folder,
			clone_choice(*clone, *no_clone),
			json,
			environment,
		)?;
		if *live {
			library.set_place_mode(space, folder, PlaceMode::Live, now, environment.rng())?;
		}
		(clones, settled)
	} else {
		(Vec::new(), Settled::Nothing)
	};
	if json {
		let (pointer, taken_away) = pointer_json(&settled);
		return print_json(
			&json!({
				"written": written.written,
				"skipped": written
					.skipped
					.iter()
					.map(|(path, why)| json!({ "path": path, "why": why }))
					.collect::<Vec<_>>(),
				"sealed": written.sealed,
				"found": written.found,
				"older": written.older,
				"differing": written.differing,
				"others": written.others,
				"linked": linked_json(&written.linked),
				"repositories": clones_json(&clones),
				"pointer": pointer,
				"pointer_taken_away": taken_away,
			}),
			output,
		);
	}
	let copy = if point == FolderPoint::Now {
		", which is this device's copy of it"
	} else {
		", a picture of the past, which is no copy"
	};
	writeln!(
		output,
		"Wrote {} into {}{copy}",
		count(written.written.len(), "file", "files"),
		into.display()
	)?;
	linked_text(&written.linked, output)?;
	for (path, why) in &written.skipped {
		writeln!(output, "skipped   {path}: {why}")?;
	}
	held_text(&written, output)?;
	sealed_text(&written.sealed, output)?;
	clones_text(&clones, output)?;
	pointer_text(&settled, output)?;
	secrets_not_given_text(library, &written.sealed, output)
}

/// The folders that a copy has links to, as they have places of their own on this device.
fn linked_json(linked: &[(String, PathBuf)]) -> Vec<serde_json::Value> {
	linked
		.iter()
		.map(|(path, own)| json!({ "path": path, "own_place": own.display().to_string() }))
		.collect()
}

/// Lists the folders that a copy has links to, as they have places of their own on this device.
fn linked_text(linked: &[(String, PathBuf)], output: &mut dyn Write) -> Result<(), CliError> {
	for (path, own) in linked {
		writeln!(
			output,
			"link      {}, to the folder's own place at {}",
			shown(path),
			own.display()
		)?;
	}
	Ok(())
}

/// What was there before a folder was written, and what came of it.
fn held_text(written: &Written, output: &mut dyn Write) -> Result<(), CliError> {
	match written.found.len() {
		0 => {}
		1 => writeln!(output, "1 file there held the space's version already")?,
		found => writeln!(
			output,
			"{found} files there held the space's version already"
		)?,
	}
	for path in &written.older {
		writeln!(
			output,
			"older     {}: an older version, which nib pull brings up to date",
			shown(path)
		)?;
	}
	for path in &written.differing {
		writeln!(
			output,
			"differs   {}: kept as an edit; nib diff shows it, nib restore writes the space's version",
			shown(path)
		)?;
	}
	match written.others.len() {
		0 => {}
		1 => writeln!(
			output,
			"1 file there is not in the space: the next commit adds it, unless .nibignore leaves it out"
		)?,
		others => writeln!(
			output,
			"{others} files there are not in the space: the next commit adds them, unless .nibignore leaves them out"
		)?,
	}
	Ok(())
}

/// The name on the disk of what `nib clone` writes when no path is given: the folder's name,
/// if it is a name a folder can have, or else the start of its ID.
fn folder_named_after(
	library: &Library,
	space: nibkeep_base::SpaceId,
	folder: EntityId,
) -> Result<String, CliError> {
	let named = library.folder_name(space, folder)?.filter(|name| {
		!name.is_empty()
			&& name != "."
			&& name != ".."
			&& !name.contains(['/', '\\'])
			&& !name.contains(char::is_control)
	});
	Ok(named.unwrap_or_else(|| short(folder)))
}

/// Takes into what a first update did what a second one did once the person agreed to
/// what the first held back.
fn merge_updates(first: &mut Updated, then: Updated) {
	first.written.extend(then.written);
	first.moved.extend(then.moved);
	first.linked.extend(then.linked);
	first.deleted.extend(then.deleted);
	first.merged.extend(then.merged);
	first.conflicts.extend(then.conflicts);
	first.unsettled = then.unsettled;
	first.kept = then.kept;
	first.skipped = then.skipped;
	first.waiting = then.waiting;
	first.held = then.held;
	first.sealed = then.sealed;
	for list in [
		&mut first.written,
		&mut first.deleted,
		&mut first.merged,
		&mut first.conflicts,
	] {
		list.sort();
		list.dedup();
	}
	first.moved.sort();
	first.moved.dedup();
}

/// The conflicts of a folder's copy, in JSON.
fn conflicts_json(conflicts: &[PlaceConflict]) -> Vec<serde_json::Value> {
	conflicts
		.iter()
		.map(|conflict| {
			let clashes: Vec<&str> = conflict
				.clashes
				.iter()
				.map(|clash| clash_name(*clash))
				.collect();
			json!({
				"path": conflict.path,
				"clashes": clashes,
				"settled": conflict.settled,
			})
		})
		.collect()
}

/// Prints the conflicts of a folder's copy: those to settle, and those settled to commit.
fn conflicts_text(conflicts: &[PlaceConflict], output: &mut dyn Write) -> Result<(), CliError> {
	for conflict in conflicts {
		let clashes: Vec<&str> = conflict
			.clashes
			.iter()
			.map(|clash| clash_name(*clash))
			.collect();
		if conflict.settled {
			writeln!(
				output,
				"settled   {}, which a commit records",
				shown(&conflict.path)
			)?;
		} else {
			writeln!(
				output,
				"conflict  {}, {}: nib resolve settles it",
				shown(&conflict.path),
				clashes.join(", ")
			)?;
		}
	}
	Ok(())
}

/// How a clash of a folder's copy is named.
const fn clash_name(clash: PlaceClash) -> &'static str {
	match clash {
		PlaceClash::Content => "content",
		PlaceClash::Files => "added apart",
		PlaceClash::Revert => "reverted",
	}
}

/// Runs `nib resolve`: settles the conflicts at the paths given, as the copy holds them, or
/// by writing the side chosen.
fn resolve_command<E: Environment>(
	library: &mut Library,
	command: &FolderCommand,
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let FolderCommand::Resolve {
		paths,
		mine,
		theirs,
		theirs_as,
		force,
	} = command
	else {
		return Ok(());
	};
	let (folder, root) = folder_here(library, environment)?;
	let theirs_as = match theirs_as {
		Some(name) => Some(nibkeep_node::path_in_place(
			&root,
			&absolute(name, environment)?,
		)?),
		None => None,
	};
	let how = match (*mine, *theirs, &theirs_as) {
		(true, _, _) => Resolution::Mine,
		(_, true, _) => Resolution::Theirs,
		(_, _, Some(name)) => Resolution::TheirsAs(name),
		_ => Resolution::Copy { force: *force },
	};
	let space = library.default_space();
	let mut settled = Vec::new();
	let mut to_commit = Vec::new();
	for path in paths {
		let path = nibkeep_node::path_in_place(&root, &absolute(path, environment)?)?;
		let resolved = match library.resolve_in_folder(space, folder.id, &path, how) {
			Err(NodeError::SecretsLocked) => {
				secrets_for(library, (environment, timings), NodeError::SecretsLocked)?;
				library.resolve_in_folder(space, folder.id, &path, how)?
			}
			resolved => resolved?,
		};
		settled.extend(resolved.settled);
		to_commit.extend(resolved.to_commit);
	}
	if json {
		return print_json(
			&json!({ "settled": settled, "to_commit": to_commit }),
			output,
		);
	}
	for path in &settled {
		writeln!(output, "settled   {}", shown(path))?;
	}
	if !to_commit.is_empty() {
		writeln!(
			output,
			"Nothing is recorded: nib commit records {}, for every device.",
			if to_commit.len() == 1 { "it" } else { "them" }
		)?;
	}
	Ok(())
}

/// Prints the secret files not written, as this device cannot read them.
fn sealed_text(sealed: &[String], output: &mut dyn Write) -> Result<(), CliError> {
	for path in sealed {
		writeln!(
			output,
			"sealed    {}: a secret file, not written here, as the secrets are locked or not on this device",
			shown(path)
		)?;
	}
	Ok(())
}

/// Prints a folder's secret files, and its ordinary files that look secret.
fn secrets_output(
	listed: &FolderSecrets,
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if json {
		return print_json(
			&json!({
				"secret": listed.secret,
				"sealed": listed.sealed,
				"looking_secret": listed.looking_secret,
			}),
			output,
		);
	}
	if listed.secret.is_empty() && listed.looking_secret.is_empty() {
		writeln!(output, "The folder has no secret files")?;
		return Ok(());
	}
	for path in &listed.secret {
		if listed.sealed.contains(path) {
			writeln!(
				output,
				"secret    {}, not written here, as the secrets are locked or not on this device",
				shown(path)
			)?;
		} else {
			writeln!(output, "secret    {}", shown(path))?;
		}
	}
	for path in &listed.looking_secret {
		writeln!(
			output,
			"ordinary  {}, which looks secret: nib commit --secret {} makes it a secret file",
			shown(path),
			shown(path)
		)?;
	}
	Ok(())
}

/// The folder of the space named, by its name or ID, with its place here if it has one; or
/// else the folder whose place here holds the current folder.
fn named_or_here<E: Environment>(
	library: &Library,
	named: Option<&str>,
	environment: &E,
) -> Result<(EntityId, Option<PathBuf>), CliError> {
	if let Some(named) = named {
		let (_, folder) = library.locate_folder(named)?;
		Ok((folder, None))
	} else {
		let (folder, root) = folder_here(library, environment).map_err(|error| match error {
			CliError::NotInFolder(here) => CliError::NoPlaceHere(here),
			error => error,
		})?;
		Ok((folder.id, Some(root)))
	}
}

/// A path given on the command line, as the space names it: relative to the current folder
/// in the place's folder here, or, for a folder named, as the space names it.
fn path_given<E: Environment>(
	path: &Path,
	root: Option<&Path>,
	environment: &E,
) -> Result<String, CliError> {
	match root {
		Some(root) => Ok(nibkeep_node::path_in_place(
			root,
			&absolute(path, environment)?,
		)?),
		None => Ok(path.to_string_lossy().replace('\\', "/")),
	}
}

/// The revision of `folder` that `named` names, or why it names none: a reference that could
/// be several entities, one of them a revision of the folder, or [`NodeError::NoRevision`], as
/// for a file's name, which names its entity.
fn revision_of(
	library: &Library,
	(space, folder): (SpaceId, EntityId),
	named: &str,
) -> Result<Result<EntityId, NodeError>, CliError> {
	let no_revision = || NodeError::NoRevision(named.to_owned());
	let found = match library.find_entity(space, named) {
		Ok(found) => found,
		Err(NodeError::NoEntity(_)) => return Ok(Err(no_revision())),
		Err(NodeError::Ambiguous {
			reference,
			candidates,
		}) => {
			for &candidate in &candidates {
				if library.folder_of_revision(space, candidate)? == Some(folder) {
					return Ok(Err(NodeError::Ambiguous {
						reference,
						candidates,
					}));
				}
			}
			return Ok(Err(no_revision()));
		}
		Err(error) => return Err(error.into()),
	};
	if library.folder_of_revision(space, found)? == Some(folder) {
		Ok(Ok(found))
	} else {
		Ok(Err(no_revision()))
	}
}

/// Whether `path` of a folder is `given`, or under it; every path is under the root, given
/// as nothing.
pub(crate) fn at_or_under(path: &str, given: &str) -> bool {
	let given = given.trim_end_matches('/');
	given.is_empty()
		|| path
			.strip_prefix(given)
			.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// How the copy of a folder in `root` differs from the space, with what Git says of the
/// repositories in it, as a commit asks it. Git runs several times for each repository, so
/// not at all where the paths to show, named or given, if any, concern none.
fn copy_diff<E: Environment>(
	library: &Library,
	(folder, root): (EntityId, &Path),
	shown: (bool, usize),
	(named, given): (&[String], &[PathBuf]),
	environment: &E,
) -> Result<Vec<FileDiff>, CliError> {
	let asked = named
		.iter()
		.map(Path::new)
		.chain(given.iter().map(PathBuf::as_path))
		.map(|path| path_given(path, Some(root), environment))
		.collect::<Result<Vec<String>, CliError>>()?;
	let space = library.default_space();
	let git = Git::from_template(&environment.git());
	let recorded = library.folder_repositories(space, folder)?;
	let concerned = |repository: &String| {
		asked
			.iter()
			.any(|path| at_or_under(repository, path) || at_or_under(path, repository))
	};
	let read = |found: &[String]| {
		let mut known = found.iter().chain(recorded.iter().map(|one| &one.path));
		if asked.is_empty() || known.any(concerned) {
			git.describe(root, found)
		} else {
			Vec::new()
		}
	};
	Ok(library.place_diff(space, folder, shown, &read)?)
}

/// Whether a file's diff is of `given` or under it, where it is or where it was.
fn diff_at_or_under(diff: &FileDiff, given: &str) -> bool {
	at_or_under(&diff.path, given)
		|| matches!(&diff.change, Change::Moved { from } if at_or_under(from, given))
}

/// The point of a folder's history given on the command line: a revision, a moment, or now.
fn point_given<E: Environment>(
	library: &Library,
	(at, as_of): (Option<&str>, Option<crate::Moment>),
	environment: &E,
) -> Result<FolderPoint, CliError> {
	if let Some(revision) = at {
		return Ok(FolderPoint::Revision(
			library.find_entity(library.default_space(), revision)?,
		));
	}
	if let Some(moment) = as_of {
		let (millis, _) = moment.resolve(&environment.time_zone())?;
		return Ok(FolderPoint::AsOf(millis.unwrap_or(0)));
	}
	Ok(FolderPoint::Now)
}

/// Whether the person agrees that the files in `at` become a folder's copies, as `preview` says.
/// With --json, nib runs for a program, which is not asked.
fn agrees_to_start<E: Environment>(
	at: &Path,
	preview: &nibkeep_node::StartPreview,
	json: bool,
	environment: &mut E,
) -> Result<bool, CliError> {
	if json {
		return Ok(false);
	}
	let repositories = if preview.repositories.is_empty() {
		String::new()
	} else {
		format!(
			", and {} recorded by their remotes",
			count(
				preview.repositories.len(),
				"Git repository",
				"Git repositories"
			)
		)
	};
	let question = format!(
		"{} in {} ({}) become copies of a new folder of the space{repositories}: a purge of a file's content deletes its copy where it was not edited. Add the folder? [y/N] ",
		count(preview.files, "file", "files"),
		at.display(),
		bytes(preview.bytes),
	);
	let answer = environment.ask(&question)?;
	Ok(answer.is_some_and(|answer| matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")))
}

/// Makes `at` a place, as `nib init` in a library does: asks the person first, unless told
/// not to, then starts the folder, and names the library in `library_folder` there, where
/// commands in the place would not find it otherwise.
fn start_command<E: Environment>(
	library: &mut Library,
	(library_folder, at, start): (&Path, &Path, Start<'_>),
	json: bool,
	(environment, timings): (&mut E, &mut Timings),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let home = match start.home {
		Some(named) => {
			let (space, folder) = library.locate_folder(named)?;
			library.choose_space(Some(space))?;
			Some(folder)
		}
		None => None,
	};
	let space = library.default_space();
	let preview = library.would_start_place((space, home), at)?;
	// Nothing starts where the file that names the library could not go.
	let ceiling = environment.ceiling();
	if let Ok(root) = nibkeep_node::resolved_path(at)
		&& pointer::needed(&root, library_folder, ceiling.as_deref())
	{
		pointer::check_place(&root)?;
	}
	if !start.yes && !agrees_to_start(at, &preview, json, environment)? {
		return Err(CliError::UnconfirmedStart);
	}
	let described = Git::from_template(&environment.git()).describe(at, &preview.repositories);
	let commit = Commit::new(start.message).with_repositories(&described);
	let now = environment.now();
	let started = match library.start_place_with((space, home), at, &commit, now, environment.rng())
	{
		Err(NodeError::SecretsNeeded(paths)) => {
			secrets_for(
				library,
				(environment, timings),
				NodeError::SecretsNeeded(paths),
			)?;
			let now = environment.now();
			library.start_place_with((space, home), at, &commit, now, environment.rng())?
		}
		started => started?,
	};
	let settled = settle_pointer(&started.root, library_folder, environment)?;
	if start.live {
		let now = environment.now();
		library.set_place_mode(
			space,
			started.folder,
			PlaceMode::Live,
			now,
			environment.rng(),
		)?;
	}
	if json {
		let (pointer, taken_away) = pointer_json(&settled);
		return print_json(
			&json!({
				"folder": started.folder.to_string(),
				"root": started.root.display().to_string(),
				"revision": revision_json(&started.committed),
				"parts": started.committed.parts,
				"changes": changes_json(&started.committed.changes),
				"repositories": changes_json(&started.committed.repositories),
				"secret": started.committed.secret,
				"pointer": pointer,
				"pointer_taken_away": taken_away,
			}),
			output,
		);
	}
	let name = library
		.folder_name(space, started.folder)?
		.unwrap_or_else(|| short(started.folder));
	let as_revision = started
		.committed
		.revision
		.map_or_else(String::new, |revision| {
			format!("as revision {}", short(revision))
		});
	writeln!(
		output,
		"Added the folder {name}, kept in {}: {}, committed {as_revision}",
		started.root.display(),
		count(started.committed.changes.len(), "file", "files"),
	)?;
	indented(output, |listed| {
		secret_text(&started.committed, listed)?;
		repositories_text(&started.committed.repositories, listed)
	})?;
	pointer_text(&settled, output)?;
	if start.live {
		mode_text(PlaceMode::Live, syncs_for_all(library).as_deref(), output)?;
	}
	Ok(())
}

/// Prints what a commit did of secret files: those it sealed for the secrets, those it
/// left, and the ordinary files that hold a secret file's content; and the deletions it
/// left, as another device's change of their files arrived while it saved.
fn secret_text(committed: &Committed, output: &mut dyn Write) -> Result<(), CliError> {
	for path in &committed.secret {
		writeln!(output, "secret    {}, sealed for the secrets", shown(path))?;
	}
	for path in &committed.left {
		writeln!(
			output,
			"left      {}: a secret file's change, which waits for the secrets",
			shown(path)
		)?;
	}
	for path in &committed.unprotected {
		writeln!(
			output,
			"plain     {}: holds a secret file's content, which the secrets do not protect here",
			shown(path)
		)?;
	}
	Ok(())
}

/// The folder whose place on this device holds the current folder, and that place.
fn folder_here<E: Environment>(
	library: &Library,
	environment: &E,
) -> Result<(CommittedFolder, PathBuf), CliError> {
	let here = current_dir(environment)?;
	let folder = library
		.place_at(library.default_space(), &here)?
		.ok_or_else(|| CliError::NotInFolder(here.clone()))?;
	let root = folder.root.clone().ok_or(CliError::NotInFolder(here))?;
	Ok((folder, root))
}

/// A place's status, for --json.
fn status_json(
	(status, repositories): (&PlaceStatus, &Repositories),
	listing: Listing,
) -> serde_json::Value {
	let skipped: Vec<serde_json::Value> = status
		.skipped
		.iter()
		.map(|(path, why)| json!({ "path": path, "why": why }))
		.collect();
	let not_kept: Vec<serde_json::Value> = status
		.not_kept
		.iter()
		.map(|(path, why)| json!({ "path": path, "why": why }))
		.collect();
	let cut_short: Vec<serde_json::Value> = status
		.cut_short
		.iter()
		.map(|cut| {
			json!({
				"revision": cut.revision.to_string(),
				"parts": cut.parts,
				"made": cut.made,
			})
		})
		.collect();
	let mut printed = json!({
			"folder": status.folder.to_string(),
			"root": status.root.display().to_string(),
			"mode": status.mode.code(),
			"changes": changes_json(&status.changes),
			"behind": status.behind,
			"conflicts": conflicts_json(&status.conflicts),
			"skipped": skipped,
			"not_kept": not_kept,
			"cut_short": cut_short,
			"secret": status.secret,
			"sealed": status.sealed,
			"read": status.read,
			"repositories": changes_json(&repositories.changes),
			"repositories_here": status.repositories,
			"linked": linked_json(&status.linked),
			"only_here": repositories
				.work
				.iter()
				.map(|(path, work)| json!({ "path": path, "work": work }))
				.collect::<Vec<_>>(),
	});
	// Only when asked, as they hold most of a folder's paths.
	if listing.clean {
		printed["clean"] = json!(status.clean);
	}
	if listing.ignored {
		printed["ignored"] = json!(status.ignored);
	}
	printed
}

/// Prints what changed in a folder's copy, and in the folder elsewhere.
fn status_output(
	(status, repositories): (&PlaceStatus, &Repositories),
	(listing, json): (Listing, bool),
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if json {
		return print_json(&status_json((status, repositories), listing), output);
	}
	// Said first, above whatever else is listed: a status that lists only what changed
	// elsewhere, or what no commit takes, does not read as changes here.
	if status.changes.is_empty() && repositories.changes.is_empty() {
		writeln!(output, "Nothing changed in the copy here")?;
	}
	changes_text(&status.changes, output)?;
	for path in &status.secret {
		writeln!(
			output,
			"secret    {}, which a commit seals for the secrets",
			shown(path)
		)?;
	}
	sealed_text(&status.sealed, output)?;
	repositories_text(&repositories.changes, output)?;
	for (path, work) in &repositories.work {
		writeln!(
			output,
			"only here {}, a Git repository: {}",
			shown(path),
			work.join(", ")
		)?;
	}
	for path in &status.behind {
		writeln!(
			output,
			"elsewhere {}, changed in the space since this copy",
			shown(path)
		)?;
	}
	conflicts_text(&status.conflicts, output)?;
	linked_text(&status.linked, output)?;
	for (path, why) in &status.skipped {
		writeln!(output, "skipped   {}: {}", shown(path), shown(why))?;
	}
	for (path, why) in &status.not_kept {
		writeln!(
			output,
			"not kept  {}, as a save on this device: {}",
			shown(path),
			shown(why)
		)?;
	}
	for cut in &status.cut_short {
		writeln!(
			output,
			"cut short revision {}: {} of {} parts; the next commit takes in the rest",
			short(cut.revision),
			cut.made,
			cut.parts
		)?;
	}
	for path in &status.clean {
		writeln!(output, "clean     {}", shown(path))?;
	}
	for path in &status.ignored {
		writeln!(output, "ignored   {}", shown(path))?;
	}
	Ok(())
}

/// Prints what a commit recorded, and how many contents it purged of files it made secret.
fn committed_output(
	(committed, purged): (&Committed, &usize),
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if json {
		return print_json(
			&json!({
				"revision": revision_json(committed),
				"parts": committed.parts,
				"changes": changes_json(&committed.changes),
				"repositories": changes_json(&committed.repositories),
				"secret": committed.secret,
				"left": committed.left,
				"unprotected": committed.unprotected,
				"made_secret": committed
					.made_secret
					.iter()
					.map(ToString::to_string)
					.collect::<Vec<_>>(),
			}),
			output,
		);
	}
	let Some(revision) = committed.revision.map(short) else {
		writeln!(output, "Nothing to commit")?;
		return indented(output, |listed| secret_text(committed, listed));
	};
	// The repositories' changes count with the files', as both are listed below.
	let recorded = committed.changes.len() + committed.repositories.len();
	let changes = count(recorded, "change", "changes");
	writeln!(output, "Committed {changes} as revision {revision}")?;
	indented(output, |listed| {
		changes_text(&committed.changes, listed)?;
		secret_text(committed, listed)?;
		repositories_text(&committed.repositories, listed)
	})?;
	if *purged > 0 {
		writeln!(
			output,
			"Purged {} of the old versions of files made secret",
			count(*purged, "content", "contents")
		)?;
	} else if !committed.made_secret.is_empty() {
		writeln!(
			output,
			"The old versions of {} made secret stay readable on every device, as nothing purged them",
			count(committed.made_secret.len(), "file", "files")
		)?;
	}
	Ok(())
}

/// Prints what `list` prints, each line set in by two spaces, as what a commit recorded is
/// listed under its line: so it does not read as a status, which lists changes not set in.
fn indented(
	output: &mut dyn Write,
	list: impl FnOnce(&mut dyn Write) -> Result<(), CliError>,
) -> Result<(), CliError> {
	let mut listed = Vec::new();
	list(&mut listed)?;
	for line in String::from_utf8_lossy(&listed).lines() {
		writeln!(output, "  {line}")?;
	}
	Ok(())
}

/// Prints changes, one a line, as a word and a path, ordered by what they are and then by
/// path: deletions first, then moves, new files, versions and executable bits.
fn changes_text(changes: &[PlaceChange], output: &mut dyn Write) -> Result<(), CliError> {
	let mut ordered: Vec<&PlaceChange> = changes.iter().collect();
	ordered.sort_by_key(|change| (rank(&change.change), change.path.as_str()));
	for change in ordered {
		let path = &shown(&change.path);
		match &change.change {
			Change::New => writeln!(output, "new       {path}")?,
			Change::Edited => writeln!(output, "edited    {path}")?,
			Change::Executable(true) => writeln!(output, "executable {path}")?,
			Change::Executable(false) => writeln!(output, "no longer executable {path}")?,
			Change::Deleted => writeln!(output, "deleted   {path}")?,
			Change::Moved { from } => writeln!(output, "moved     {path}, from {}", shown(from))?,
			Change::Unknown => writeln!(
				output,
				"edited    {path}, from a version this device does not know"
			)?,
		}
	}
	Ok(())
}

/// The order changes are shown in.
fn rank(change: &Change) -> u8 {
	match change {
		Change::Deleted => 0,
		Change::Moved { .. } => 1,
		Change::New => 2,
		Change::Edited | Change::Unknown => 3,
		Change::Executable(_) => 4,
	}
}

/// Changes in JSON.
fn changes_json(changes: &[PlaceChange]) -> Vec<serde_json::Value> {
	changes
		.iter()
		.map(|change| {
			let (what, from, executable) = match &change.change {
				Change::New => ("new", None, None),
				Change::Edited => ("edited", None, None),
				Change::Executable(executable) => ("executable", None, Some(*executable)),
				Change::Deleted => ("deleted", None, None),
				Change::Moved { from } => ("moved", Some(from.as_str()), None),
				Change::Unknown => ("unknown", None, None),
			};
			let mut shown = json!({ "path": change.path, "change": what });
			if let Some(from) = from {
				shown["from"] = json!(from);
			}
			if let Some(executable) = executable {
				shown["executable"] = json!(executable);
			}
			shown
		})
		.collect()
}

/// The revision of a commit in JSON, if it made one.
fn revision_json(committed: &Committed) -> Option<String> {
	committed.revision.map(|revision| revision.to_string())
}

/// A number of bytes, as a person reads it.
pub(crate) fn bytes(bytes: u64) -> String {
	const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
	if bytes < 1_000 {
		return count(
			usize::try_from(bytes).unwrap_or(usize::MAX),
			"byte",
			"bytes",
		);
	}
	let mut value = u128::from(bytes);
	let mut unit = 0;
	while value >= 1_000_000 && unit < UNITS.len() - 1 {
		value /= 1_000;
		unit += 1;
	}
	// One decimal, from what is left in thousands.
	let tenths = value / 100;
	format!("{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
}

/// Who made a change, for people: the user's name, and the AI agent through which they
/// made it, if one did.
fn who(author: Option<&nibkeep_node::Author>) -> String {
	let Some(author) = author else {
		return "unknown".to_owned();
	};
	let user = author
		.user
		.name
		.clone()
		.unwrap_or_else(|| "unknown".to_owned());
	match &author.ai_agent {
		Some(ai_agent) => format!("{user}, through {ai_agent}"),
		None => user,
	}
}

/// Who made a change, in JSON.
fn author_json(author: Option<&nibkeep_node::Author>) -> serde_json::Value {
	author.map_or(serde_json::Value::Null, |author| {
		json!({
			"user": author.user.id.to_string(),
			"name": author.user.name,
			"replica": author.replica.to_string(),
			"ai_agent": author.ai_agent,
		})
	})
}

/// A moment in JSON: milliseconds since 1970, in RFC 3339, in UTC.
pub(crate) fn moment_json(millis: u64) -> serde_json::Value {
	i64::try_from(millis)
		.ok()
		.and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
		.map_or_else(|| json!(millis), |timestamp| json!(timestamp.to_string()))
}

/// Prints a folder's log: each change, newest first, with its revision, time, author and
/// message, and what it did.
fn log_output(
	log: &[FolderLogEntry],
	json: bool,
	zone: &jiff::tz::TimeZone,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if json {
		let entries: Vec<serde_json::Value> = log
			.iter()
			.map(|entry| {
				json!({
					"change": entry.change,
					"at": moment_json(entry.at),
					"author": author_json(entry.author.as_ref()),
					"revision": entry.revision.map(|revision| revision.to_string()),
					"message": entry.message,
					"arrived": entry.part.map(|(arrived, parts)| json!({ "parts": arrived, "of": parts })),
					"changes": changes_json(&entry.changes),
					"repositories": changes_json(&entry.repositories),
					"in_copy": entry.in_copy,
				})
			})
			.collect();
		return print_json(&json!(entries), output);
	}
	for (number, entry) in log.iter().enumerate() {
		if number > 0 {
			writeln!(output)?;
		}
		let what = match entry.revision {
			Some(revision) => format!("revision {}", short(revision)),
			// One save or several, which no command takes by a name.
			None => "saved".to_owned(),
		};
		let part = entry.part.map_or_else(String::new, |(arrived, parts)| {
			format!(", {arrived} of {parts} parts so far")
		});
		let waiting = if entry.in_copy == Some(false) {
			", not in the copy here yet"
		} else {
			""
		};
		writeln!(
			output,
			"{what}  {}  {}{part}{waiting}",
			moment_text(entry.at, zone),
			who(entry.author.as_ref())
		)?;
		if let Some(message) = &entry.message {
			for line in message.lines() {
				writeln!(output, "    {line}")?;
			}
		}
		indented(output, |listed| {
			changes_text(&entry.changes, listed)?;
			repositories_text(&entry.repositories, listed)
		})?;
	}
	Ok(())
}

/// A diff, for --json.
pub(crate) fn diff_json(diffs: &[FileDiff]) -> serde_json::Value {
	let shown: Vec<serde_json::Value> = diffs
		.iter()
		.map(|diff| {
			let mut shown = changes_json(&[PlaceChange {
				path: diff.path.clone(),
				change: diff.change.clone(),
			}])
			.remove(0);
			shown["patch"] = json!(diff.patch);
			shown["binary"] = json!(diff.binary);
			shown["secret"] = json!(diff.secret);
			shown["repository"] = json!(diff.repository);
			shown
		})
		.collect();
	json!(shown)
}

/// Git's default colors of a diff, as escapes that start them: bold for files and their
/// headers, cyan for the header of each hunk, red for removed lines and green for added ones.
const BOLD: &str = "\u{1b}[1m";
const CYAN: &str = "\u{1b}[36m";
const RED: &str = "\u{1b}[31m";
const GREEN: &str = "\u{1b}[32m";
/// The escape that ends a color, as Git writes it, before the line break.
const PLAIN: &str = "\u{1b}[m";

/// Prints a diff: each file's or repository's change, and the lines of text that changed, in
/// Git's colors if `colors` says so.
pub(crate) fn diff_text(
	diffs: &[FileDiff],
	colors: bool,
	output: &mut Printer<'_>,
) -> Result<(), CliError> {
	if diffs.is_empty() {
		writeln!(output, "No differences")?;
		return Ok(());
	}
	for diff in diffs {
		let mut change = Vec::new();
		let changed = [PlaceChange {
			path: diff.path.clone(),
			change: diff.change.clone(),
		}];
		if diff.repository {
			repositories_text(&changed, &mut change)?;
		} else {
			changes_text(&changed, &mut change)?;
		}
		for line in String::from_utf8_lossy(&change).split_inclusive('\n') {
			colored_line(line, colors.then_some(BOLD), output)?;
		}
		if let Some(patch) = &diff.patch {
			let (headers, hunks) = headers_and_hunks(diff, patch);
			for text in [&headers, hunks] {
				if colors {
					colored_patch(text, output)?;
				} else {
					output.write_all(text.as_bytes())?;
				}
			}
		} else if diff.secret {
			writeln!(
				output,
				"  a secret file; nib diff --secrets shows its lines"
			)?;
		} else if diff.binary {
			writeln!(output, "  versions differ; not text")?;
		}
	}
	Ok(())
}

/// The headers of a file's patch, which name it, each as one row, as a path may hold line
/// breaks, with which it could show a change of another file; and the hunks that follow, as
/// they are.
fn headers_and_hunks<'a>(diff: &FileDiff, patch: &'a str) -> (String, &'a str) {
	let from = match &diff.change {
		Change::Moved { from } => from,
		_ => &diff.path,
	};
	let headers = |from: &str, to: &str| format!("--- a/{from}\n+++ b/{to}\n");
	patch.strip_prefix(&headers(from, &diff.path)).map_or_else(
		|| (String::new(), patch),
		|hunks| (headers(&in_row(from), &in_row(&diff.path)), hunks),
	)
}

/// Prints a unified diff in Git's colors: its headers bold, up to the first hunk, as a
/// removed line may start as a header does; each hunk's header cyan; removed lines red and
/// added ones green; and the lines around them, and the note that a file ends without a
/// line break, as they are.
fn colored_patch(patch: &str, output: &mut Printer<'_>) -> io::Result<()> {
	let mut in_hunks = false;
	for line in patch.split_inclusive('\n') {
		in_hunks |= line.starts_with("@@");
		let color = match line.as_bytes().first() {
			_ if !in_hunks => Some(BOLD),
			Some(b'@') => Some(CYAN),
			Some(b'-') => Some(RED),
			Some(b'+') => Some(GREEN),
			_ => None,
		};
		colored_line(line, color, output)?;
	}
	Ok(())
}

/// Prints a line, with its line break if it has one, in a color if one is given, which
/// ends before the line break and the carriage return that belongs to it, as Git's does.
fn colored_line(
	line: &str,
	color: Option<&'static str>,
	output: &mut Printer<'_>,
) -> io::Result<()> {
	let Some(color) = color else {
		return output.write_all(line.as_bytes());
	};
	let text = line.strip_suffix('\n').unwrap_or(line);
	let text = text.strip_suffix('\r').unwrap_or(text);
	output.code(color)?;
	output.write_all(text.as_bytes())?;
	output.code(PLAIN)?;
	output.write_all(&line.as_bytes()[text.len()..])
}

/// Prints blame: each line, as it is, after the revision, author and time that last changed
/// it.
fn blame_output(
	blame: &[BlameLine],
	json: bool,
	zone: &jiff::tz::TimeZone,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if json {
		let lines: Vec<serde_json::Value> = blame
			.iter()
			.map(|line| {
				json!({
					"text": line.text,
					"revision": line.revision.map(|revision| revision.to_string()),
					"author": author_json(line.author.as_ref()),
					"at": moment_json(line.at),
				})
			})
			.collect();
		return print_json(&json!(lines), output);
	}
	let names: Vec<String> = blame.iter().map(|line| who(line.author.as_ref())).collect();
	let width = names
		.iter()
		.map(|name| name.chars().count())
		.max()
		.unwrap_or(0);
	for (line, name) in blame.iter().zip(&names) {
		let revision = line.revision.map_or_else(|| "--------".to_owned(), short);
		write!(
			output,
			"{revision}  {name:<width$}  {}  ",
			moment_text(line.at, zone)
		)?;
		output.write_all(line.text.as_bytes())?;
		writeln!(output)?;
	}
	Ok(())
}

/// The saves that a command kept what it wrote over or deleted as, by path.
fn kept_json(kept: &[(String, SaveId)]) -> Vec<serde_json::Value> {
	(kept.iter())
		.map(|(path, save)| json!({ "path": path, "save": saves::name(*save) }))
		.collect()
}

/// Prints what writing wrote, each path after `word`, and what it skipped, with why.
fn written_output(
	written: &Written,
	word: &str,
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if json {
		let skipped: Vec<serde_json::Value> = written
			.skipped
			.iter()
			.map(|(path, why)| json!({ "path": path, "why": why }))
			.collect();
		let aside: Vec<serde_json::Value> = written
			.aside
			.iter()
			.map(|(path, to)| json!({ "path": path, "to": to }))
			.collect();
		let moved: Vec<serde_json::Value> = written
			.moved
			.iter()
			.map(|(from, to)| json!({ "from": from, "to": to }))
			.collect();
		return print_json(
			&json!({
				"written": written.written,
				"moved": moved,
				"skipped": skipped,
				"sealed": written.sealed,
				"aside": aside,
				"kept": kept_json(&written.kept),
			}),
			output,
		);
	}
	for (from, to) in &written.moved {
		writeln!(output, "moved     {to}, back from {from}")?;
	}
	for path in &written.written {
		let aside = (written.aside.iter())
			.find(|(at, _)| at == path)
			.map(|(_, beside)| beside.clone());
		let kept = written.kept.iter().find(|(at, _)| at == path);
		match aside.or_else(|| kept.map(|(_, save)| saves::name(*save))) {
			Some(held) => writeln!(output, "{word} {path}, your edits kept as {held}")?,
			None => writeln!(output, "{word} {path}")?,
		}
	}
	for (path, why) in &written.skipped {
		writeln!(output, "skipped   {path}: {why}")?;
	}
	sealed_text(&written.sealed, output)
}

/// Prints what undoing a revision wrote.
fn reverted_output(
	reverted: &Reverted,
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	if json {
		let skipped: Vec<serde_json::Value> = reverted
			.skipped
			.iter()
			.map(|(path, why)| json!({ "path": path, "why": why }))
			.collect();
		let moved: Vec<serde_json::Value> = reverted
			.moved
			.iter()
			.map(|(from, to)| json!({ "from": from, "to": to }))
			.collect();
		return print_json(
			&json!({
				"written": reverted.written,
				"deleted": reverted.deleted,
				"moved": moved,
				"conflicts": reverted.conflicts,
				"skipped": skipped,
			}),
			output,
		);
	}
	for (from, to) in &reverted.moved {
		writeln!(output, "moved     {to}, back from {from}")?;
	}
	for path in &reverted.deleted {
		writeln!(output, "deleted   {path}")?;
	}
	for path in &reverted.written {
		writeln!(output, "written   {path}")?;
	}
	for path in &reverted.conflicts {
		writeln!(output, "conflict  {path}")?;
	}
	for (path, why) in &reverted.skipped {
		writeln!(output, "skipped   {path}: {why}")?;
	}
	writeln!(
		output,
		"Nothing is recorded: nib commit records what you keep."
	)?;
	Ok(())
}

/// Prints what updating the copy did.
fn updated_output(
	(updated, clones): (&Updated, &[(ToClone, Cloning)]),
	json: bool,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let with_why = |list: &[(String, String)]| -> Vec<serde_json::Value> {
		list.iter()
			.map(|(path, why)| json!({ "path": path, "why": why }))
			.collect()
	};
	if json {
		let moved: Vec<serde_json::Value> = updated
			.moved
			.iter()
			.map(|(from, to)| json!({ "from": from, "to": to }))
			.collect();
		let waiting: Vec<serde_json::Value> = updated
			.waiting
			.iter()
			.map(
				|cut| json!({ "revision": cut.revision.to_string(), "parts": cut.parts, "made": cut.made }),
			)
			.collect();
		return print_json(
			&json!({
				"written": updated.written,
				"moved": moved,
				"linked": linked_json(&updated.linked),
				"deleted": updated.deleted,
				"merged": updated.merged,
				"conflicts": updated.conflicts,
				"unsettled": updated.unsettled,
				"kept": with_why(&updated.kept),
				"skipped": with_why(&updated.skipped),
				"waiting": waiting,
				"held": updated.held,
				"sealed": updated.sealed,
				"repositories": clones_json(clones),
			}),
			output,
		);
	}
	if *updated == Updated::default() && clones.is_empty() {
		writeln!(output, "The copy here is as the space has the folder")?;
		return Ok(());
	}
	for (from, to) in &updated.moved {
		writeln!(output, "moved     {}, from {}", shown(to), shown(from))?;
	}
	for path in &updated.deleted {
		writeln!(output, "deleted   {}", shown(path))?;
	}
	for path in &updated.written {
		writeln!(output, "written   {}", shown(path))?;
	}
	linked_text(&updated.linked, output)?;
	for path in &updated.merged {
		writeln!(output, "merged    {}", shown(path))?;
	}
	for path in &updated.conflicts {
		writeln!(output, "conflict  {}: nib resolve settles it", shown(path))?;
	}
	for path in &updated.unsettled {
		writeln!(
			output,
			"unsettled {}, left as it is: nib resolve settles it",
			shown(path)
		)?;
	}
	for (path, why) in &updated.kept {
		writeln!(output, "kept      {}: {}", shown(path), shown(why))?;
	}
	for (path, why) in &updated.skipped {
		writeln!(output, "skipped   {}: {}", shown(path), shown(why))?;
	}
	for cut in &updated.waiting {
		writeln!(
			output,
			"waiting   revision {}: {} of {} parts have arrived",
			short(cut.revision),
			cut.made,
			cut.parts
		)?;
	}
	for held in &updated.held {
		writeln!(
			output,
			"held      {}: changed elsewhere, which could expose a secret; written once you agree",
			shown(held)
		)?;
	}
	sealed_text(&updated.sealed, output)?;
	clones_text(clones, output)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_path_shows_no_change_of_another_file_in_a_diff() {
		// As a system other than Windows lets a file be named.
		let path = "a\n+++ b/a\n@@ -1 +1 @@\n-safe\n+unsafe\n";
		let shown = "a\\n+++ b/a\\n@@ -1 +1 @@\\n-safe\\n+unsafe\\n";
		let hunks = "@@ -1 +1 @@\n-one\n+two\rthree\n";
		let diff = FileDiff {
			path: path.to_owned(),
			change: Change::Moved {
				from: "old".to_owned(),
			},
			patch: Some(format!("--- a/old\n+++ b/{path}\n{hunks}")),
			binary: false,
			secret: false,
			repository: false,
		};
		let mut output = Vec::new();
		diff_text(&[diff], false, &mut Printer::new(&mut output, false)).expect("prints");
		let output = String::from_utf8(output).expect("text");
		assert!(
			output.ends_with(&format!("--- a/old\n+++ b/{shown}\n{hunks}")),
			"{output:?}"
		);
		assert_eq!(output.lines().count(), 6, "{output:?}");
	}
}
