"""What the tests of this folder read in the text of a Rust file: enough to tell code from
comments, strings and tests, and no parser of the language.
"""

import re

# A comment, a string or a character. A lifetime, such as 'static, is none of them.
TOKEN = re.compile(
	r"//[^\n]*"
	r"|/\*.*?\*/"
	r'|\b(?:b|c)?r(?P<raw>#*)".*?"(?P=raw)'
	r'|"(?:\\.|[^"\\])*"'
	r"|'(?:\\(?:x[0-9a-fA-F]{2}|u\{[^}]*\}|.)|[^\\'\n])'",
	re.S,
)
CFG = re.compile(r"#\s*\[\s*cfg\s*\(")
ATTRIBUTE = re.compile(r"\s*#\s*(?=\[)")
ITEM = re.compile(
	r"\s*(?:pub\b|fn|mod|impl|use|struct|enum|union|trait|const|static|type|async|unsafe|extern)\b"
)
# What may stand between a function's attributes and its `fn`.
MODIFIER = re.compile(r'\b(?:pub(?:\s*\([^()]*\))?|async|const|unsafe|extern(?:\s*" *")?)$')
OPENS = {"(": ")", "[": "]", "{": "}"}
CLOSES = set(OPENS.values())


def spaces(text):
	return re.sub(r"[^\n]", " ", text)


def masked(text):
	"""The text with spaces in place of every comment and of what strings and characters hold,
	and all else where it was."""
	def blank(token):
		found = token.group()
		if found.startswith("/"):
			return spaces(found)
		quote = re.search("[\"']", found).group()
		start, end = found.index(quote) + 1, found.rindex(quote)
		return found[:start] + spaces(found[start:end]) + found[end:]
	return TOKEN.sub(blank, text)


def closing(code, at):
	"""The place of the bracket that closes the one at `at`, in masked text."""
	depth = 0
	for place in range(at, len(code)):
		depth += (code[place] in OPENS) - (code[place] in CLOSES)
		if depth == 0:
			return place
	raise ValueError("a bracket without its end")


def opening(code, at):
	"""The place of the bracket that the one at `at` closes, in masked text."""
	depth = 0
	for place in range(at, -1, -1):
		depth += (code[place] in CLOSES) - (code[place] in OPENS)
		if depth == 0:
			return place
	raise ValueError("a bracket without its beginning")


def parts(code, at):
	"""Where each part between commas begins and ends, in the bracket that opens at `at` of
	masked text."""
	found, place, end = [], at + 1, closing(code, at)
	begins = place
	while place < end:
		if code[place] in OPENS:
			place = closing(code, place)
		elif code[place] == ",":
			found.append((begins, place))
			begins = place + 1
		place += 1
	# A comma may follow the last one.
	return found + [(begins, end)] if code[begins:end].strip() else found


def may_hold(condition):
	"""Whether the condition of a `cfg` may hold in a build that is not one of the tests."""
	condition = condition.strip()
	of = re.match(r"(all|any)\s*(?=\()", condition)
	if of:
		held = [may_hold(condition[start:end]) for start, end in parts(condition, of.end())]
		return all(held) if of.group(1) == "all" else any(held)
	return condition != "test"


def without_tests(text):
	"""The text with spaces in place of each item that only the tests are built with."""
	code, kept, done = masked(text), "", 0
	for found in CFG.finditer(code):
		opens = found.end() - 1
		if found.start() < done or may_hold(code[opens + 1:closing(code, opens)]):
			continue
		end = item_end(code, closing(code, code.index("[", found.start())) + 1)
		kept += text[done:found.start()] + spaces(text[found.start():end])
		done = end
	return kept + text[done:]


def item_end(code, at):
	"""The end of the item that follows the attribute before `at`, in masked text: that of its
	block, its semicolon, or, of what is no item, such as a field, its comma."""
	while attribute := ATTRIBUTE.match(code, at):
		at = closing(code, attribute.end()) + 1
	ends = ";" if ITEM.match(code, at) else ";,"
	while at < len(code) and code[at] not in CLOSES:
		if code[at] == "{":
			return closing(code, at) + 1
		if code[at] in OPENS:
			at = closing(code, at)
		elif code[at] in ends:
			return at + 1
		at += 1
	return at


def attributes(text, name):
	"""The attributes of each function of this name, as they are written, the last first."""
	code, functions = masked(text), []
	for function in re.finditer(rf"\bfn\s+{re.escape(name)}\s*[(<]", code):
		before, found = code[:function.start()].rstrip(), []
		while True:
			if modifier := MODIFIER.search(before):
				before = before[:modifier.start()].rstrip()
				continue
			if not before.endswith("]"):
				break
			start = code[:opening(before, len(before) - 1)].rstrip()
			if not start.endswith("#"):
				break
			found.append(text[len(start) - 1:len(before)])
			before = start[:-1].rstrip()
		functions.append(found)
	return functions
