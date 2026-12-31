"""Every context that something is signed with has its line in the cryptography
specification, which says who signs it, for whom and for where, and every line there is of
a context that the code uses.

Run it from anywhere: python3 -m unittest discover -s scripts/tests
"""

import pathlib
import re
import unittest

from rust_source import closing, masked, parts, without_tests

ROOT = pathlib.Path(__file__).resolve().parent.parent.parent
SPECIFICATION = ROOT / "docs" / "spec" / "crypto.md"
HEADING = "### What is signed"
KEYS = pathlib.PurePath("crates/nibkeep-crypto/src/signature.rs")

# A constant that may hold a context.
CONSTANT = re.compile(r'\b(?:const|static)\s+(\w+)\s*:\s*&\s*(?:\'static\s+)?str\s*=\s*"([^"]*)"\s*;')
PATH = re.compile(r"(?:\w+\s*::\s*)*[A-Z][A-Z0-9_]*")
FUNCTION = re.compile(r"\bfn\s+(\w+)\s*(?=\()")
# The first parameters of a function that signs or checks with the context that it is given.
WITH_CONTEXT = re.compile(r"\s*&\s*self\s*,\s*context\s*:\s*&\s*'static\s+str\s*,")

# The samples of messages for the fuzz targets are signed with this, which no code checks.
SAMPLE = (pathlib.PurePath("crates/nibkeep-sync/src/lib.rs"), '"sample"')


def sources():
	"""The code of what is shipped, by path: without tests and what is for them alone."""
	return {
		pathlib.PurePath(path.relative_to(ROOT)): without_tests(path.read_text(encoding="utf-8"))
		for path in sorted((*ROOT.glob("crates/*/src/**/*.rs"), *ROOT.glob("apps/*/src/**/*.rs")))
	}


def signing(text):
	"""The methods that sign or check with a context, each with the number of its arguments, and
	the types that have them, in the code of the keys."""
	code, methods, types = masked(text), {}, set()
	for block in re.finditer(r"\bimpl\s+(\w+)\s*(?=\{)", code):
		for function in FUNCTION.finditer(code, block.end(), closing(code, block.end())):
			if WITH_CONTEXT.match(code, function.end() + 1):
				methods[function.group(1)] = len(parts(code, function.end())) - 1
				types.add(block.group(1))
	return methods, types


def used(text, methods, types):
	"""What the calls of these methods give as the context, as it is written, but where a method
	of the same name hands on the context that it is given: its own calls count."""
	code = masked(text)
	functions = list(FUNCTION.finditer(code))
	call = re.compile(rf"(?:(\w+|>)\s*::|\.)\s*({'|'.join(methods)})\s*(?=\()")
	for found in call.finditer(code):
		of, method = found.groups()
		given = [text[start:end].strip() for start, end in parts(code, found.end())]
		if of in types or of == ">":
			# Called by the type's name, or a trait's, the key comes first.
			given = given[1:]
		elif of:
			continue
		# Another type's method of the name takes no context.
		if len(given) != methods[method]:
			continue
		within = [function for function in functions if function.start() < found.start()]
		if given[0] == "context" and within and within[-1].group(1) in methods and (
			WITH_CONTEXT.match(code, within[-1].end() + 1)
		):
			continue
		yield given[0]


def constants_of(files):
	"""The values of the constants of each name, by the path of the file."""
	constants = {}
	for path, text in files.items():
		for name, value in CONSTANT.findall(text):
			constants.setdefault(name, {}).setdefault(path, set()).add(value)
	return constants


def modules(path):
	"""The names that a path in code may give the file: its own, its folder's, its crate's."""
	return {path.stem, path.parent.name, path.parts[1].replace("-", "_")}


def value_of(name, path, constants):
	"""The value of the constant that a file calls `name`, if it can be only one: that of the
	module that the name gives, or else its own, its crate's, or that of any crate."""
	*within, name = re.split(r"\s*::\s*", name)
	places = constants.get(name, {})
	for chosen in (
		[place for place in places if within and within[-1] in modules(place)],
		[place for place in places if place == path],
		[place for place in places if place.parts[:2] == path.parts[:2]],
		places,
	):
		values = set().union(*(places[place] for place in chosen))
		if values:
			return values.pop() if len(values) == 1 else None
	return None


def signed_in_code(files, methods, types):
	"""The contexts that the code signs or checks with, and what it gives as one that is no
	constant whose value is found, by path."""
	contexts, unknown = set(), []
	constants = constants_of(files)
	for path, text in files.items():
		for given in used(text, methods, types):
			if (path, given) == SAMPLE:
				continue
			value = value_of(given, path, constants) if PATH.fullmatch(given) else None
			if value is None:
				unknown.append(f"{path.as_posix()}: {given}")
			else:
				contexts.add(value)
	return contexts, unknown


def listed():
	"""The contexts in the first column of the specification's tables of what is signed."""
	text = SPECIFICATION.read_text(encoding="utf-8")
	section = text.split(HEADING, 1)[1].split("\n## ", 1)[0]
	return set(re.findall(r"^\| `(nibkeep [^`]*)`", section, re.M))


class SignedFormats(unittest.TestCase):
	def test_every_signed_format_says_for_whom_and_where(self):
		files = sources()
		contexts, unknown = signed_in_code(files, *signing(files[KEYS]))
		self.assertEqual(unknown, [], "contexts that are no constant")
		self.assertGreater(len(contexts), 10, "the code's contexts were not found")
		self.assertEqual(
			contexts - listed(), set(), f"no line in {SPECIFICATION.name}, {HEADING}",
		)
		self.assertEqual(listed() - contexts, set(), "lines of contexts that no code uses")


# Code made up for the tests below: two keys, and a crate that signs with them.
A_KEY = """
impl fmt::Debug for Secret { fn fmt(&self, f: &mut Formatter) {} }
impl Secret {
	pub fn sign(&self, context: &'static str, message: &[u8]) -> Signature { todo!() }
	pub fn derive(&self, context: &'static str) -> Key { todo!() }
}
impl Public {
	pub fn verify(
		&self,
		context: &'static str,
		message: &[u8],
		signature: &Signature,
	) -> bool { self.0.verify(context, message, signature) }
}
"""


class Scanner(unittest.TestCase):
	def signed(self, **files):
		"""What is found in files of the crate `made`, by their names."""
		files = {
			pathlib.PurePath(f"crates/made/src/{name}.rs"): without_tests(text)
			for name, text in files.items()
		}
		return signed_in_code(files, *signing(A_KEY))

	def test_the_methods_that_sign_are_those_of_the_keys(self):
		self.assertEqual(signing(A_KEY), ({"sign": 2, "verify": 3}, {"Secret", "Public"}))
		methods, types = signing(sources()[KEYS])
		self.assertEqual(methods, {"sign": 2, "sign_ed25519": 2, "verify": 3})
		self.assertIn("SigningKey", types)

	def test_a_constant_is_found_by_its_name_and_by_its_path(self):
		one = 'pub const ONE: &str = "nibkeep one";'
		for call in (
			"key.sign(ONE, m)", "key.sign(\n\tone::ONE,\n\tm,\n)", "key.sign(crate::one::ONE, m)",
			"key.verify(Self::ONE, &f(a, b), s)", "Secret::sign(&key, one::ONE, m)",
			"<Secret as Signs>::sign(&key, ONE, m)",
		):
			with self.subTest(call):
				self.assertEqual(self.signed(one=one, two=f"fn f() {{ {call} }}"), ({"nibkeep one"}, []))

	def test_a_path_names_the_constant_of_its_module_and_a_name_the_files_own(self):
		one = 'pub const CONTEXT: &str = "nibkeep one";'
		two = 'const CONTEXT: &str = "nibkeep two"; fn f() { key.sign(%s, m) }'
		self.assertEqual(self.signed(one=one, two=two % "one::CONTEXT"), ({"nibkeep one"}, []))
		self.assertEqual(self.signed(one=one, two=two % "CONTEXT"), ({"nibkeep two"}, []))
		# Of two others, neither is meant for sure.
		three = "fn f() { key.sign(CONTEXT, m) }"
		_, unknown = self.signed(one=one, two=two % "CONTEXT", three=three)
		self.assertEqual(unknown, ["crates/made/src/three.rs: CONTEXT"])

	def test_whatever_else_is_given_as_a_context_is_told(self):
		for given in ('"nibkeep one"', '"another"', "context", "of(kind)", "ELSEWHERE", "self.context"):
			with self.subTest(given):
				found = self.signed(one=f"fn f(context: &'static str) {{ key.sign({given}, m) }}")
				self.assertEqual(found, (set(), [f"crates/made/src/one.rs: {given}"]))

	def test_a_method_that_hands_on_its_context_counts_where_it_is_called(self):
		one = """
		impl Holder {
			fn sign(&self, context: &'static str, message: &[u8]) { self.key.sign(context, message) }
			fn hello(&self) { self.sign(HELLO, b"hello") }
		}
		const HELLO: &str =
			"nibkeep hello";
		"""
		self.assertEqual(self.signed(one=one), ({"nibkeep hello"}, []))

	def test_what_signs_no_context_is_none(self):
		one = """
		// key.sign("a comment", m)
		/* key.sign("another", m) */
		const TEXT: &str = "key.sign(ONE, m)";
		fn f() { library.verify(now); change.verify(); dalek.sign(&m); Choice::sign(&key, space); }
		"""
		self.assertEqual(self.signed(one=one), (set(), []))

	def test_what_only_tests_are_built_with_signs_nothing(self):
		signs = 'fn f() { key.sign("a test", "}") }'
		for text in (
			f"#[cfg(test)]\nmod tests {{\n\t{signs}\n}}\n",
			f"mod inner {{\n\t#[cfg(test)]\n\tmod tests {{\n\t\t{signs}\n\t}}\n}}\n",
			f"#[cfg(test)]\n#[expect(\n\tclippy::all,\n\treason = \"}}\"\n)]\npub(crate) mod t {{ {signs} }}",
			f"#[allow(unused)]\n#[cfg(all(test, any(unix, windows)))]\n// Why.\nmod t {{ {signs} }}",
			f"#[cfg(test)]\n{signs}",
			f"#[cfg(test)]\nfn g<A, B>(a: [A; 2]) {{ {signs} }}",
		):
			with self.subTest(text):
				self.assertEqual(self.signed(one=text), (set(), []))
				# What comes after it counts.
				after = f'{text}\nconst ONE: &str = "nibkeep one";\nfn h() {{ key.sign(ONE, m) }}'
				self.assertEqual(self.signed(one=after), ({"nibkeep one"}, []))

	def test_what_is_built_without_tests_too_counts(self):
		signs = 'const ONE: &str = "nibkeep one"; fn f() { key.sign(ONE, m) }'
		for condition in ("not(test)", "any(test, windows)", "windows", 'feature = "test"'):
			with self.subTest(condition):
				text = f"#[cfg({condition})]\nmod inner {{ {signs} }}"
				self.assertEqual(self.signed(one=text), ({"nibkeep one"}, []))


if __name__ == "__main__":
	unittest.main()
