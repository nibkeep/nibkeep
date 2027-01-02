//! `nib mailbox`: mailboxes on relays, through which the person's devices, and the members of
//! their spaces, sync when they are never online at the same time (`docs/spec/sync.md`,
//! section 8; `docs/spec/identity.md`, section 12).

use std::collections::BTreeSet;
use std::io::Write;

use clap::Subcommand;
use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use nibkeep_base::{MailboxId, SpaceId};
use nibkeep_crypto::RecoveryCode;
use nibkeep_node::mailbox::MailboxLink;
use nibkeep_node::{
	Address, Library, MailboxAsk, MailboxNotices, MailboxSyncedWith, NodeError, UsedMailbox,
};

use crate::environment::Environment;
use crate::{Cli, CliError, clock, output, parse_size};

/// What `nib mailbox` can do.
#[derive(Debug, Subcommand)]
pub enum MailboxCommand {
	/// Opens a mailbox from its link, and puts your personal space in it.
	///
	/// The link is the one that the relay's operator gave you. This device becomes the mailbox's first owner device, and your other devices become
	/// owner devices as it syncs with the mailbox. They learn of the mailbox at their next
	/// sync with this device, or with the mailbox, once they use it. It then syncs with the
	/// mailbox at once.
	Open {
		/// The link, which starts with nibkeep:mailbox/.
		#[arg(value_parser = parse_mailbox_link)]
		link: MailboxLink,
		/// The largest file that the mailbox keeps until you release it, such as 1MiB, the
		/// default, which keeps documents and small pictures. A larger file, as most photos
		/// and videos, is temporary: kept 30 days at most, long enough for your other devices
		/// to take it, and the first to go when the mailbox is full.
		#[arg(long, value_name = "SIZE", value_parser = parse_size, default_value = "1MiB")]
		keep: u64,
	},
	/// Puts a space in a mailbox, so that its devices sync through it.
	///
	/// The mailbox is one that you use already. In a shared space, only an admin may, and its members use the mailbox only while its
	/// owner is a member there. A space names two mailboxes at most. Given again with another
	/// --keep, it changes the largest file kept.
	Add {
		/// The space, by its name or the start of its ID.
		space: String,
		/// The mailbox, by the start of its ID, where you use several.
		#[arg(long, value_name = "ID")]
		mailbox: Option<String>,
		/// The largest file that the mailbox keeps for the space until it is released, such
		/// as 1MiB, the default; a larger one is temporary, kept 30 days at most.
		#[arg(long, value_name = "SIZE", value_parser = parse_size, default_value = "1MiB")]
		keep: u64,
	},
	/// Takes a space out of a mailbox.
	///
	/// Your devices stop syncing the space with it. Where the mailbox is yours, your devices
	/// order it to destroy what it holds of the space, which it does after its wait.
	Remove {
		/// The space, by its name or the start of its ID.
		space: String,
		/// The mailbox, by the start of its ID, where the space names two.
		#[arg(long, value_name = "ID")]
		mailbox: Option<String>,
	},
	/// Lists the mailboxes that you use, and how each stands.
	///
	/// By mailbox: its relay, its owner, the spaces in it and whether another person chose
	/// it for them, its last sync from this device, the storage that it uses and its limit,
	/// and the orders that it waits to carry out, with the objections to them. It connects
	/// to each mailbox to read how it stands.
	List,
	/// Says whether a mailbox of yours is kept away from home.
	///
	/// A mailbox counts as no copy until you say that its relay is away from home, as a
	/// server in a data center or at a friend's is. Say so of no relay that runs at home or
	/// on a device of yours, as on your NAS: its disk counts already, and a fire would take
	/// both copies. The files that it keeps for good then
	/// count as copies there, as on a disk that you keep away, as its relay finds them intact
	/// every 4 weeks; the temporary ones do not. After 30 days, a device may let go of a file
	/// that it does not keep because the mailbox has it, with at least one other disk, if its
	/// policy is then met and the relay proves that it holds it.
	Mark {
		/// The mailbox, by the start of its ID, where you own several.
		mailbox: Option<String>,
		/// Its relay is kept away from home.
		#[arg(long)]
		away: bool,
		/// It is not, or you do not know: the mailbox counts as no copy.
		#[arg(long, conflicts_with = "away", required_unless_present = "away")]
		home: bool,
	},
	/// Cancels an order that a mailbox of yours waits to carry out.
	///
	/// A mailbox destroys what an order names only after its wait, 30 days unless you set
	/// it longer, so that an infected device destroys nothing at once.
	Cancel {
		/// The order's number, as nib mailbox list shows it.
		number: u64,
		/// The mailbox, by the start of its ID, where you own several.
		#[arg(long, value_name = "ID")]
		mailbox: Option<String>,
	},
	/// Lifts the objections to an order of a mailbox of yours.
	///
	/// The order then waits its time again before the mailbox carries it out. A device that
	/// disagrees with an order, as with a purge that does not count for it,
	/// objects to it, which stops it until you decide.
	Lift {
		/// The order's number, as nib mailbox list shows it.
		number: u64,
		/// The mailbox, by the start of its ID, where you own several.
		#[arg(long, value_name = "ID")]
		mailbox: Option<String>,
	},
	/// Sets how many days a mailbox of yours waits before an order.
	///
	/// From the relay's own wait, usually 30 days, to 365, before it carries out an order.
	Wait {
		/// The days to wait.
		days: u32,
		/// The mailbox, by the start of its ID, where you own several.
		#[arg(long, value_name = "ID")]
		mailbox: Option<String>,
	},
	/// Closes a mailbox of yours.
	///
	/// It takes every space out of the mailbox, and orders the relay to destroy it, which it
	/// does after its wait; until then, nib mailbox cancel keeps it. Sync your other devices
	/// with this one first: a device that still holds a space that names the mailbox cancels
	/// the order.
	Close {
		/// The mailbox, by the start of its ID.
		mailbox: String,
	},
	/// Takes this device's place at your mailboxes with your recovery code.
	///
	/// nib asks for the code. Use it where your library came back while a relay was not
	/// reached, or where another device took this one off: the mailbox then takes this
	/// device's changes again. nib recovery restore does it by itself.
	Join,
	/// Renews the plan of a mailbox of yours with a link.
	///
	/// The link is one that the relay's operator, or the service that sold you the plan, gave
	/// you for the mailbox that you use: it carries a later token, which sets the mailbox's
	/// storage limit, whether the relay forwards for its devices, and when the plan ends. A
	/// mailbox whose plan ended takes nothing until it is renewed, and its relay destroys it
	/// after its wait.
	Renew {
		/// The link, which starts with nibkeep:mailbox/.
		#[arg(value_parser = parse_mailbox_link)]
		link: MailboxLink,
	},
	/// Moves a mailbox of yours to the relay where its operator moved it.
	///
	/// The relay's operator moves the mailbox, with all it holds, to another relay, where it
	/// keeps its ID. This device checks that it answers there, then changes the records of
	/// it in your personal space and in the spaces where you are an admin; your other devices
	/// and the members of those spaces sync with it there from their next sync. A space whose
	/// record another admin wrote names the old relay until that admin moves it too.
	Move {
		/// The mailbox, by the start of its ID.
		mailbox: String,
		/// The new relay: its endpoint ID, an at sign, and the host and port of its mailbox
		/// endpoint, as ENDPOINT@relay.example.org:53340.
		#[arg(long, value_name = "ENDPOINT@HOST:PORT", value_parser = parse_new_place)]
		to: ([u8; 32], Address),
	},
}

/// Reads a relay's place from the command line: `ENDPOINT@HOST:PORT`.
fn parse_new_place(text: &str) -> Result<([u8; 32], Address), String> {
	let wrong = || {
		format!(
			"{text:?} is not a relay's place: its endpoint ID, an at sign, and the host and port of its mailbox endpoint, as ENDPOINT@relay.example.org:53340"
		)
	};
	let (endpoint, at) = text.trim().split_once('@').ok_or_else(wrong)?;
	let endpoint = nibkeep_node::mailbox::from_z_base_32(endpoint).ok_or_else(wrong)?;
	let at: Address = at.parse().map_err(|_| wrong())?;
	Ok((endpoint, at))
}

/// Reads a mailbox's link from the command line.
fn parse_mailbox_link(text: &str) -> Result<MailboxLink, String> {
	text.parse()
		.map_err(|_| NodeError::NotAMailboxLink(text.to_owned()).to_string())
}

/// Runs `nib mailbox`.
pub(crate) fn command<E: Environment>(
	library: &mut Library,
	command: &MailboxCommand,
	cli: &Cli,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let json = cli.json;
	let now = clock(environment);
	match command {
		MailboxCommand::Open { link, keep } => {
			open(library, (link, *keep), cli, environment, output)
		}
		MailboxCommand::Add {
			space,
			mailbox,
			keep,
		} => {
			let space = library.find_space(space)?;
			let used = which_mailbox(library, mailbox.as_deref(), false)?;
			let record = nibkeep_node::MailboxRecord {
				relay: used.relay,
				at: used.at.clone(),
				mailbox: used.mailbox,
				owner: used.owner,
				kept: *keep,
			};
			library.name_mailbox(space, &record, now(), environment.rng())?;
			let name = space_name(library, space)?;
			output::mailbox_named((&name, space), &used, *keep, json, output)
		}
		MailboxCommand::Remove { space, mailbox } => {
			let space = library.find_space(space)?;
			remove(
				library,
				(space, mailbox.as_deref()),
				cli,
				environment,
				output,
			)
		}
		MailboxCommand::List => list(library, cli, environment, output),
		MailboxCommand::Mark { mailbox, away, .. } => {
			let used = which_mailbox(library, mailbox.as_deref(), true)?;
			library.count_mailbox(&used, *away, now(), environment.rng())?;
			output::mailbox_marked(&used, *away, json, output)
		}
		MailboxCommand::Cancel { number, mailbox } => {
			let ask = MailboxAsk::Cancel(*number);
			ask_own_mailbox(library, (mailbox.as_deref(), &ask), cli, &now, output)
		}
		MailboxCommand::Lift { number, mailbox } => {
			let ask = MailboxAsk::Lift(*number);
			ask_own_mailbox(library, (mailbox.as_deref(), &ask), cli, &now, output)
		}
		MailboxCommand::Wait { days, mailbox } => {
			let ask = MailboxAsk::Wait(*days);
			ask_own_mailbox(library, (mailbox.as_deref(), &ask), cli, &now, output)
		}
		MailboxCommand::Close { mailbox } => close(library, mailbox, cli, environment, output),
		MailboxCommand::Join => {
			which_mailbox_of_own(library)?;
			let code =
				crate::typed_recovery_code("Your recovery code: ", environment, json, output)?;
			let joined = join_own(library, &code, environment)?;
			output::mailboxes_joined(&joined, json, output)?;
			match joined.iter().filter(|with| with.synced.is_err()).count() {
				0 => Ok(()),
				failed => Err(CliError::SyncsFailed(failed)),
			}
		}
		MailboxCommand::Renew { link } => {
			let network = library.network(cli.network(false))?;
			let state = nibkeep_node::renew_mailbox(library, &network, link, &now)?;
			output::mailbox_renewed(link.token.mailbox, &state, json, output)
		}
		MailboxCommand::Move { mailbox, to } => {
			let used = which_mailbox(library, Some(mailbox), true)?;
			let network = library.network(cli.network(false))?;
			let records = library.sync_records(UnwrapErr(SysRng))?;
			let moved = nibkeep_node::move_mailbox(
				library,
				&network,
				(&used, Some(&records)),
				(to.0, &to.1),
				&now,
				environment.rng(),
			)?;
			let mut names = Vec::new();
			for space in moved.moved.iter().chain(&moved.left) {
				names.push((*space, space_name(library, *space)?));
			}
			output::mailbox_moved((&used, to), &moved, &names, json, output)
		}
	}
}

/// Takes this device's place at each mailbox of the person's own, by their recovery code, and
/// syncs with it; nothing where they have none.
pub(crate) fn join_own<E: Environment>(
	library: &mut Library,
	code: &RecoveryCode,
	environment: &mut E,
) -> Result<Vec<MailboxSyncedWith>, CliError> {
	if !library.mailboxes_in_use()?.iter().any(|used| used.own) {
		return Ok(Vec::new());
	}
	let now = clock(environment);
	let network = library.network(nibkeep_node::NetworkOptions {
		discovery: false,
		port: None,
		accept: false,
		direct: true,
	})?;
	let records = library.sync_records(UnwrapErr(SysRng))?;
	let at = (&network, Some(&records));
	Ok(nibkeep_node::join_mailboxes(
		library,
		at,
		code,
		&now,
		environment.rng(),
	)?)
}

/// Refuses a command on the person's own mailboxes where they have none.
fn which_mailbox_of_own(library: &Library) -> Result<(), CliError> {
	if library.mailboxes_in_use()?.iter().any(|used| used.own) {
		return Ok(());
	}
	which_mailbox(library, None, true).map(drop)
}

/// A space's name, or its ID where it has none.
fn space_name(library: &Library, space: SpaceId) -> Result<String, CliError> {
	Ok(library
		.space_name(space)?
		.unwrap_or_else(|| space.to_string()))
}

/// Runs `nib mailbox open`: opens the mailbox, which takes the personal space, and syncs with
/// it at once.
fn open<E: Environment>(
	library: &mut Library,
	(link, keep): (&MailboxLink, u64),
	cli: &Cli,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let now = clock(environment);
	let network = library.network(cli.network(false))?;
	let record =
		nibkeep_node::open_mailbox(library, &network, link, keep, &now, environment.rng())?;
	let records = library.sync_records(UnwrapErr(SysRng))?;
	let synced = nibkeep_node::sync_with_mailboxes(
		library,
		&network,
		Some(&records),
		&now,
		environment.rng(),
	)?;
	let keeps = link.token.plan.storage.is_some();
	output::mailbox_opened((&record, keeps), &synced, cli.json, output)
}

/// Runs `nib mailbox remove`: takes the space out of the mailbox, and, where the mailbox is
/// the person's, orders it to destroy the logs that no space names there any more.
fn remove<E: Environment>(
	library: &mut Library,
	(space, mailbox): (SpaceId, Option<&str>),
	cli: &Cli,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let now = clock(environment);
	let named = library.named_mailboxes(space)?;
	let chosen = choose(
		named.iter().map(|named| named.record.mailbox).collect(),
		mailbox,
		"the space names no mailbox",
	)?;
	let before = library
		.mailboxes_in_use()?
		.into_iter()
		.find(|used| used.mailbox == chosen);
	// The personal space's record says that the mailbox is the person's: taken out while
	// another space names it, the devices would control it no more.
	if space == library.personal_space()
		&& let Some(other) = before
			.iter()
			.filter(|used| used.own)
			.flat_map(|used| &used.spaces)
			.find(|used| used.space != space)
	{
		let name = space_name(library, other.space)?;
		return Err(NodeError::PersonalSpaceLast(name).into());
	}
	library.unname_mailbox(space, chosen, now(), environment.rng())?;
	// Ordered now, as no device syncs with a mailbox that no space names any more, to order
	// it then.
	let mut ordered = None;
	if let Some(used) = before.filter(|used| used.own) {
		let still: BTreeSet<SpaceId> = library
			.mailboxes_in_use()?
			.into_iter()
			.filter(|after| after.mailbox == chosen)
			.flat_map(|after| after.logs)
			.collect();
		let logs: Vec<SpaceId> = used
			.logs
			.iter()
			.filter(|log| !still.contains(log))
			.copied()
			.collect();
		if !logs.is_empty() {
			let network = library.network(cli.network(false))?;
			let ask = MailboxAsk::RemoveLogs(logs);
			ordered = Some(nibkeep_node::ask_mailbox(
				library, &network, &used, &ask, &now,
			));
		}
	}
	let name = space_name(library, space)?;
	output::mailbox_unnamed((&name, chosen), ordered.as_ref(), cli.json, output)
}

/// Runs `nib mailbox list`: each mailbox in use, with how it answers.
fn list<E: Environment>(
	library: &mut Library,
	cli: &Cli,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let now = clock(environment);
	let used = library.mailboxes_in_use()?;
	let network = library.network(cli.network(false))?;
	let records = library.sync_records(UnwrapErr(SysRng))?.mailboxes()?;
	let mut listed = Vec::new();
	for mailbox in used {
		let state = nibkeep_node::mailbox_state(library, &network, &mailbox, &now);
		let mut spaces = Vec::with_capacity(mailbox.spaces.len());
		for used in &mailbox.spaces {
			spaces.push((used.clone(), space_name(library, used.space)?));
		}
		let record = records.get(&mailbox.mailbox).cloned();
		let notices = match &state {
			Ok(standing) => MailboxNotices::of(library, &mailbox, &standing.state)?,
			Err(_) => MailboxNotices::default(),
		};
		listed.push(output::ListedMailbox {
			away: library.mailbox_counts(&mailbox)?,
			mailbox,
			spaces,
			record,
			notices,
			state,
		});
	}
	let zone = environment.time_zone();
	output::mailboxes(&listed, &zone, cli.json, output)
}

/// Runs `nib mailbox close`: takes the mailbox out of every space that names it, then orders
/// it closed; refuses before anything where a space names it that this device may not take
/// it out of, as the owner devices that hold that space would cancel the order.
fn close<E: Environment>(
	library: &mut Library,
	mailbox: &str,
	cli: &Cli,
	environment: &mut E,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let now = clock(environment);
	let used = which_mailbox(library, Some(mailbox), true)?;
	let mut naming = Vec::new();
	for space in library.spaces() {
		let names = library.named_mailboxes(space).is_ok_and(|named| {
			named
				.iter()
				.any(|named| named.record.mailbox == used.mailbox)
		});
		if !names {
			continue;
		}
		if library.check_may_name_mailbox(space).is_err() {
			let name = space_name(library, space)?;
			return Err(NodeError::MailboxStillNamed(name).into());
		}
		naming.push(space);
	}
	for space in naming {
		library.unname_mailbox(space, used.mailbox, now(), environment.rng())?;
	}
	let network = library.network(cli.network(false))?;
	let made = nibkeep_node::ask_mailbox(library, &network, &used, &MailboxAsk::Close, &now)?;
	output::mailbox_asked(&used, &MailboxAsk::Close, &made, cli.json, output)
}

/// Asks a mailbox of the person's, chosen by the start of its ID if given, as an owner
/// device.
fn ask_own_mailbox(
	library: &mut Library,
	(mailbox, ask): (Option<&str>, &MailboxAsk),
	cli: &Cli,
	now: &dyn Fn() -> u64,
	output: &mut dyn Write,
) -> Result<(), CliError> {
	let used = which_mailbox(library, mailbox, true)?;
	let network = library.network(cli.network(false))?;
	let made = nibkeep_node::ask_mailbox(library, &network, &used, ask, now)?;
	output::mailbox_asked(&used, ask, &made, cli.json, output)
}

/// The mailbox that this device uses, by the start of its ID if given, or the one it uses;
/// with `own`, among those of the person's own.
fn which_mailbox(
	library: &Library,
	given: Option<&str>,
	own: bool,
) -> Result<UsedMailbox, CliError> {
	let mut used: Vec<UsedMailbox> = library
		.mailboxes_in_use()?
		.into_iter()
		.filter(|used| used.own || !own)
		.collect();
	let none = if own {
		"you use no mailbox of your own: open one with nib mailbox open"
	} else {
		"you use no mailbox: open one with nib mailbox open"
	};
	let chosen = choose(used.iter().map(|used| used.mailbox).collect(), given, none)?;
	used.retain(|used| used.mailbox == chosen);
	Ok(used.remove(0))
}

/// The one of `mailboxes` whose ID starts with `given`, or the only one if none is given.
fn choose(
	mailboxes: Vec<MailboxId>,
	given: Option<&str>,
	none: &str,
) -> Result<MailboxId, CliError> {
	let all = mailboxes
		.iter()
		.map(ToString::to_string)
		.collect::<Vec<_>>()
		.join(", ");
	let found: Vec<MailboxId> = match given {
		Some(given) => {
			let given = given.trim().to_lowercase();
			mailboxes
				.into_iter()
				.filter(|mailbox| !given.is_empty() && mailbox.to_string().starts_with(&given))
				.collect()
		}
		None => mailboxes,
	};
	match found[..] {
		[one] => Ok(one),
		[] if given.is_some() && !all.is_empty() => Err(NodeError::WhichMailbox(format!(
			"no mailbox's ID starts with {}: give one of {all}",
			given.unwrap_or_default()
		))
		.into()),
		[] => Err(NodeError::WhichMailbox(none.to_owned()).into()),
		_ => Err(NodeError::WhichMailbox(format!(
			"several mailboxes fit: give one with --mailbox, of {all}"
		))
		.into()),
	}
}
