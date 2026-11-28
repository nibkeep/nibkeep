//! The differences between two sequences of tokens, found by Myers' algorithm in linear
//! space, with limits of work that every replica counts alike.

use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Range;

/// A run of tokens that differ between two sequences: `old` of the first is replaced by
/// `new` of the second. One of them may be empty, never both. Two hunks of one diff have
/// at least one equal token between them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
	/// The tokens of the first sequence that are replaced.
	pub old: Range<usize>,
	/// The tokens of the second sequence that replace them.
	pub new: Range<usize>,
}

/// The steps a diff or a merge may take, each a comparison of two tokens or a diagonal
/// visited: past them, every range not yet diffed is one hunk.
const BUDGET: u64 = 1 << 26;

/// The fewest rounds of Myers' search before it stops looking for the fewest changes and
/// splits where it reached furthest. A range of `n` tokens allows `√n` rounds, if more.
const LEAST_ROUNDS: usize = 256;

/// What is left of the steps that one diff or one merge may take.
#[derive(Debug)]
pub(crate) struct Budget(u64);

impl Budget {
	/// The steps of one diff or one merge.
	pub(crate) fn new() -> Self {
		Self(BUDGET)
	}

	fn spend(&mut self, steps: usize) {
		let steps = u64::try_from(steps).unwrap_or(u64::MAX);
		self.0 = self.0.saturating_sub(steps.saturating_add(1));
	}

	fn spent(&self) -> bool {
		self.0 == 0
	}
}

/// The runs of tokens that differ between `old` and `new`, in order.
///
/// Of the ways to turn `old` into `new`, it finds one with the fewest tokens deleted and
/// inserted, unless the texts are large and differ much: then a diff stops at its limits,
/// as the specification says, and its hunks may hold equal tokens.
///
/// ```
/// use nibkeep_merge::{Hunk, diff};
///
/// let hunks = diff(&["a", "b", "c"], &["a", "B", "c", "d"]);
/// assert_eq!(
///     hunks,
///     [Hunk { old: 1..2, new: 1..2 }, Hunk { old: 3..3, new: 3..4 }]
/// );
/// ```
#[must_use]
pub fn diff<T: Hash + Eq>(old: &[T], new: &[T]) -> Vec<Hunk> {
	diff_within(old, new, &mut Budget::new())
}

/// [`diff`], taking its steps from `budget`.
pub(crate) fn diff_within<T: Hash + Eq>(old: &[T], new: &[T], budget: &mut Budget) -> Vec<Hunk> {
	let (old, new) = numbered(old, new);
	hunks(&old, &new, budget)
}

/// The tokens of both sequences as numbers, equal where the tokens are, so that comparing
/// two takes the same time however long they are.
fn numbered<T: Hash + Eq>(old: &[T], new: &[T]) -> (Vec<usize>, Vec<usize>) {
	let mut numbers: HashMap<&T, usize> = HashMap::new();
	let mut number = |token| {
		let next = numbers.len();
		*numbers.entry(token).or_insert(next)
	};
	let old = old.iter().map(&mut number).collect();
	let new = new.iter().map(&mut number).collect();
	(old, new)
}

/// What is left to do, last first.
enum Work {
	/// Ranges to diff.
	Diff(Range<usize>, Range<usize>),
	/// A run of equal tokens: where it starts in each sequence, and its length.
	Same(usize, usize, usize),
}

/// The hunks between two sequences of numbers.
fn hunks(a: &[usize], b: &[usize], budget: &mut Budget) -> Vec<Hunk> {
	let mut same: Vec<(usize, usize, usize)> = Vec::new();
	let mut work = vec![Work::Diff(0..a.len(), 0..b.len())];
	while let Some(next) = work.pop() {
		let (mut xs, mut ys) = match next {
			Work::Same(x, y, length) => {
				same.push((x, y, length));
				continue;
			}
			Work::Diff(xs, ys) => (xs, ys),
		};
		if budget.spent() {
			continue;
		}
		let prefix = a[xs.clone()]
			.iter()
			.zip(&b[ys.clone()])
			.take_while(|(x, y)| x == y)
			.count();
		budget.spend(prefix);
		if prefix > 0 {
			same.push((xs.start, ys.start, prefix));
		}
		xs.start += prefix;
		ys.start += prefix;
		let suffix = a[xs.clone()]
			.iter()
			.rev()
			.zip(b[ys.clone()].iter().rev())
			.take_while(|(x, y)| x == y)
			.count();
		budget.spend(suffix);
		xs.end -= suffix;
		ys.end -= suffix;
		if suffix > 0 {
			work.push(Work::Same(xs.end, ys.end, suffix));
		}
		if xs.is_empty() || ys.is_empty() {
			continue;
		}
		if let Some((x, y)) = bisect(&a[xs.clone()], &b[ys.clone()], budget) {
			work.push(Work::Diff(xs.start + x..xs.end, ys.start + y..ys.end));
			work.push(Work::Diff(xs.start..xs.start + x, ys.start..ys.start + y));
		}
	}
	let mut hunks = Vec::new();
	let (mut x, mut y) = (0, 0);
	for (from_x, from_y, length) in same {
		if from_x > x || from_y > y {
			hunks.push(Hunk {
				old: x..from_x,
				new: y..from_y,
			});
		}
		x = from_x + length;
		y = from_y + length;
	}
	if x < a.len() || y < b.len() {
		hunks.push(Hunk {
			old: x..a.len(),
			new: y..b.len(),
		});
	}
	hunks
}

/// The furthest point of one round of a search: how far it came, as the tokens behind it
/// in both sequences, and where it is, counted from where the search starts.
type Furthest = Option<(isize, isize, isize)>;

/// One direction of Myers' search.
struct Search {
	/// The furthest x on each diagonal k = x - y, at index k plus the offset, -1 where no
	/// path reached.
	far: Vec<isize>,
	/// How many diagonals at the low and at the high edge the search leaves out, as their
	/// paths ran past the end of a range.
	low: isize,
	high: isize,
}

#[allow(
	clippy::cast_possible_wrap,
	clippy::cast_sign_loss,
	reason = "lengths of slices fit an isize, and every index is checked not to be negative"
)]
#[allow(clippy::many_single_char_names, reason = "the names of Myers' paper")]
impl Search {
	/// A search of at most `limit` rounds, whose offset is `limit + 1`.
	fn new(limit: isize) -> Self {
		let mut far = vec![-1; (2 * limit + 3) as usize];
		far[(limit + 2) as usize] = 0;
		Self {
			far,
			low: 0,
			high: 0,
		}
	}

	/// The furthest x on diagonal `k`, if a path reached it.
	fn at(&self, offset: isize, k: isize) -> Option<isize> {
		let i = offset + k;
		let x = *self.far.get(usize::try_from(i).ok()?)?;
		(x != -1).then_some(x)
	}

	/// Round `d`: extends the path on each diagonal by one change, then along the tokens
	/// that `same` says are equal, and asks `meets` of each point within the ranges whether
	/// the other direction's paths meet it there. Ends at the first point where they do,
	/// with the split that `meets` gives; otherwise gives the round's furthest point.
	fn round(
		&mut self,
		d: isize,
		(n, m, offset): (isize, isize, isize),
		budget: &mut Budget,
		same: impl Fn(isize, isize) -> bool,
		mut meets: impl FnMut(isize, isize, isize) -> Option<(isize, isize)>,
	) -> Result<Furthest, (isize, isize)> {
		let mut furthest: Furthest = None;
		let mut k = -d + self.low;
		while k <= d - self.high {
			let i = (offset + k) as usize;
			let mut x = if k == -d || (k != d && self.far[i - 1] < self.far[i + 1]) {
				self.far[i + 1]
			} else {
				self.far[i - 1] + 1
			};
			let mut y = x - k;
			let start = x;
			while x >= 0 && y >= 0 && x < n && y < m && same(x, y) {
				x += 1;
				y += 1;
			}
			budget.spend((x - start).max(0) as usize);
			self.far[i] = x;
			if x > n {
				self.high += 2;
			} else if y > m {
				self.low += 2;
			} else if x >= 0 && y >= 0 {
				if furthest.is_none_or(|(far, _, _)| x + y > far) {
					furthest = Some((x + y, x, y));
				}
				if let Some(split) = meets(k, x, y) {
					return Err(split);
				}
			}
			k += 2;
		}
		Ok(furthest)
	}
}

/// Where to split two ranges that differ at their first and at their last token, so that
/// the fewest changes go through the point: Myers' search from both ends, diagonal by
/// diagonal, until a path from the start meets one from the end. Past the rounds it may
/// take, where either search reached furthest, the one from the start if both reached as
/// far. `None` where the ranges have no token in common, the budget ran out, or no point
/// would make either range shorter: the ranges are then one hunk.
#[allow(
	clippy::cast_possible_wrap,
	clippy::cast_sign_loss,
	reason = "lengths of slices fit an isize, and every index is checked not to be negative"
)]
#[allow(clippy::many_single_char_names, reason = "the names of Myers' paper")]
fn bisect(a: &[usize], b: &[usize], budget: &mut Budget) -> Option<(usize, usize)> {
	let (n, m) = (a.len() as isize, b.len() as isize);
	let rounds = (n + m + 1) / 2;
	let allowed = LEAST_ROUNDS.max((a.len() + b.len()).isqrt()) as isize;
	let limit = rounds.min(allowed);
	let offset = limit + 1;
	let delta = n - m;
	let odd = delta % 2 != 0;
	let on_grid = |x: isize, y: isize| (0..=n).contains(&x) && (0..=m).contains(&y);
	let split = |(x, y): (isize, isize)| {
		(on_grid(x, y) && x + y > 0 && x + y < n + m).then_some((x as usize, y as usize))
	};
	let mut forward = Search::new(limit);
	let mut backward = Search::new(limit);
	let (mut ahead, mut behind): (Furthest, Furthest) = (None, None);
	for d in 0..limit {
		// The forward search meets the backward one where the lengths differ by an odd
		// number, and splits where its own path is.
		let met = forward.round(
			d,
			(n, m, offset),
			budget,
			|x, y| a[x as usize] == b[y as usize],
			|k, x, y| {
				let back = backward.at(offset, delta - k).filter(|_| odd)?;
				(on_grid(back, back - (delta - k)) && n - back <= x).then_some((x, y))
			},
		);
		ahead = match met {
			Ok(furthest) => furthest,
			Err(point) => return split(point),
		};
		// The backward search meets the forward one otherwise, and splits where the forward
		// path is.
		let met = backward.round(
			d,
			(n, m, offset),
			budget,
			|x, y| a[(n - x - 1) as usize] == b[(m - y - 1) as usize],
			|k, x, _| {
				let x_ahead = forward.at(offset, delta - k).filter(|_| !odd)?;
				let y_ahead = x_ahead - (delta - k);
				(on_grid(x_ahead, y_ahead) && n - x <= x_ahead).then_some((x_ahead, y_ahead))
			},
		);
		behind = match met {
			Ok(furthest) => furthest.map(|(far, x, y)| (far, n - x, m - y)),
			Err(point) => return split(point),
		};
		if budget.spent() {
			return None;
		}
	}
	if limit == rounds {
		// Every round taken, and the paths never met: the ranges have no token in common.
		return None;
	}
	let furthest = match (ahead, behind) {
		(Some(ahead), Some(behind)) if behind.0 > ahead.0 => behind,
		(Some(ahead), _) => ahead,
		(None, behind) => behind?,
	};
	split((furthest.1, furthest.2))
}
