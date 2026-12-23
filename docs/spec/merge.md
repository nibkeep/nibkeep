# Merging text

- **Version:** 1

Two texts made apart from one base merge three ways: the base and two sides, ours and theirs. Every replica must find the same merge of the same three texts, so the merge depends on them alone, never on time or on the device. This specification says how. A tree's update merges text files this way ([technical design](../Technical-design.md#152-merging-text)), and so does undoing a revision.

## 1. Tokens

A merge compares texts as sequences of tokens, first lines, then words.

- **A line** is a run of bytes that ends with a line feed (0x0A), which belongs to it. The last line of a text has none if the text does not end with one. A carriage return is part of its line.
- **A word** is a segment of UTF-8 text between two of Unicode's default word boundaries ([UAX #29](https://www.unicode.org/reports/tr29/), Unicode 17.0). Spaces, punctuation and line ends are segments too, so the words of a text join to make it. `don't`, `3.14` and an emoji with its skin tone are one word each; each Han character is a word.

## 2. Differences

The difference between two sequences of tokens is a list of hunks, in order. A hunk replaces a run of the first sequence by a run of the second; one of the runs may be empty. Two hunks have at least one equal token between them. The hunks of two ranges are found in four steps:

1. The tokens that are equal at the start of both ranges are equal, and then those equal at their end.
2. If either range is now empty, what is left is one hunk.
3. Otherwise the ranges split at a point that a shortest edit path goes through, found by Myers' search from both ends ("An O(ND) Difference Algorithm and Its Variations", 1986, section 4b), and each half goes through these steps again. In each round `d`, from 0, the forward search extends its paths on the diagonals from `-d` to `d`, two by two, then the backward search does. Each leaves out, from then on, a diagonal at either edge whose path ran past the end of a range. Where the ranges' lengths differ by an odd number, the forward search checks for a meeting, and the split is the end of its path on that diagonal. Otherwise the backward search checks, and the split is the end of the forward path on the diagonal where they meet. Where several shortest paths exist, the one this search takes is part of this specification; the test vectors fix it.
4. **Limits.** The search of ranges of `n` tokens in all takes at most `max(256, ⌊√n⌋)` rounds. Past them, the ranges split where either search reached furthest, counted in tokens of both ranges, the forward search's point if both reached as far. One diff or one merge takes at most 2²⁶ steps, each a comparison of two tokens or a diagonal visited, step 1 included. Once they are taken, every range not yet diffed is one hunk. Where the ranges have no token in common, they are one hunk.

So past its limits a diff holds equal tokens in its hunks, and a merge clashes where it would merge.

## 3. Merging

A merge finds each side's hunks against the base, by lines:

1. **Regions.** A hunk of either side, with every hunk of either side that overlaps or touches it in the base, and every hunk that overlaps or touches those, makes one region. Two hunks touch where one ends at the base token where the other starts, also where either is empty, as an insertion is.
2. **What each region becomes.** A region with the hunks of one side takes that side's text. A region whose two sides' texts are equal takes that text once. Any other region clashes.
3. **Between regions,** the base's text, which both sides kept.
4. **Words.** A region of lines that clashes is merged again by words, by the same rules, if its texts in the base, ours and theirs are UTF-8. What clashes there is a clash of the merge. A region of lines that is not UTF-8 clashes whole.

The merge is the sequence of its pieces: clean text, and clashes, each with the base's text and each side's. Two clean pieces are joined, and no clean piece is empty. The merge treats both sides alike: swapping them swaps the sides of each clash and changes nothing else.

## 4. Conflict markers

A merge whose pieces clash is written with Git's conflict markers, the base shown, as `git merge-file --diff3` writes them:

```text
<<<<<<< OURS
our text
||||||| BASE
the base's text
=======
their text
>>>>>>> THEIRS
```

- Markers start lines. So each clash takes in the lines it is on: from the line feed before it to the one after it. The text that merged on those lines is in all three, so the three differ in the clashes alone.
- Clashes that share a line go between one pair of markers.
- A text between markers that is not empty and does not end with a line feed gets one.
- A marker with an empty label is the seven characters alone.

Files in a place take the labels `ours`, `original` and `theirs`.

## 5. Test vectors

Texts are written as JSON strings. Each merge gives its pieces, a clean one as a string and a clash as `{base, ours, theirs}`.

1. A spelling fixed on one side and a sentence added on the other:
   - base `"Mix flor, milk and two eggs. Fry on a hot pan.\n"`
   - ours `"Mix flour, milk and two eggs. Fry on a hot pan.\n"`
   - theirs `"Mix flor, milk and two eggs. Fry on a hot pan. Serve with jam.\n"`
   - merge `"Mix flour, milk and two eggs. Fry on a hot pan. Serve with jam.\n"`
2. A word changed on both sides, beside changes that merge:
   - base `"Mix flor, milk and two eggs.\n"`
   - ours `"Mix flour, milk and three eggs.\n"`
   - theirs `"Mix flor, milk and 2 eggs. Serve with jam.\n"`
   - merge `"Mix flour, milk and "`, `{"two", "three", "2"}`, `" eggs. Serve with jam.\n"`
   - with markers, labelled `ours`, `base` and `theirs`: `"<<<<<<< ours\nMix flour, milk and three eggs. Serve with jam.\n||||||| base\nMix flour, milk and two eggs. Serve with jam.\n=======\nMix flour, milk and 2 eggs. Serve with jam.\n>>>>>>> theirs\n"`
3. A change made alike on both sides, beside another:
   - base `"Call foo twice.\nThen stop.\n"`
   - ours `"Call bar twice.\nThen stop.\n"`
   - theirs `"Call bar twice.\nThen rest.\n"`
   - merge `"Call bar twice.\nThen rest.\n"`
4. Changes of neighbouring lines, which touch as lines and not as words:
   - base `"one\ntwo\n"`, ours `"ONE\ntwo\n"`, theirs `"one\nTWO\n"`
   - merge `"ONE\nTWO\n"`
5. Two insertions at one place:
   - base `"a\nc\n"`, ours `"a\nb1\nc\n"`, theirs `"a\nb2\nc\n"`
   - merge `"a\n"`, `{"", "b1\n", "b2\n"}`, `"c\n"`
6. An edit and a removal of one line:
   - base `"Milk\nEggs\n"`, ours `"Milk\n"`, theirs `"Milk\nTwo eggs\n"`
   - merge `"Milk\n"`, `{"Eggs\n", "", "Two eggs\n"}`
7. A deletion that touches a change:
   - base `"a big red car"`, ours `"a red car"`, theirs `"a big blue car"`
   - merge `"a "`, `{"big red", "red", "big blue"}`, `" car"`
8. Text that is not UTF-8, in hexadecimal:
   - base `636166e9206175206c6169740a`, ours `636166e9206e6f69720a`, theirs `436166e9206175206c6169740a`
   - merge one clash of the three texts whole.
9. Two shortest diffs, of which the search takes one: from the tokens `a b` to `b a`, the hunks replace tokens 0 to 1 of the first by nothing, and nothing at 2 by token 1 of the second: `a` is deleted and inserted after `b`.
