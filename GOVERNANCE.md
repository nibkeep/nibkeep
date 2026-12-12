# Governance

How NibKeep is run: who decides, how you can influence a decision, and what may be built on your work.

## Who decides

NibKeep has one maintainer, [Andrey Martynyuk](https://github.com/andrey-martynyuk), who started it. The maintainer reviews and merges changes, makes the releases, and has the last word where people do not agree.

The project is young, and one person is enough to keep it consistent, but not enough to keep it safe for long. Someone who has sent good changes for a while, and reviews those of others with care, may be invited to become a maintainer too. If that interests you, say so.

## How decisions are made

- **In writing, and in public.** What NibKeep is for is in the [design guidelines](docs/Design.md), and how it is built, with the reasons, in the [technical design](docs/Technical-design.md). What is stored and sent is in the [specifications](docs/spec/README.md), and what comes next in the [plan](docs/Plan.md).
- **Anyone may propose a change,** to the code or to a decision. Start with an issue or a discussion that says what the problem is. An argument counts for what it says, not for who makes it.
- **A decision comes with its reasons,** also when the answer is no. When a decision changes, the document that holds it changes in the same pull request.
- **A change to a format needs the most care,** as data written today must still be readable in decades. It needs a new version of that format and an update of its specification, and is agreed on in an issue before anyone writes code.
- **The same rules hold for everyone.** The maintainer's changes also come as pull requests that pass the same checks. With one maintainer, nobody else has to approve them, but anyone may comment.

Security problems and reports about conduct are the exceptions to working in public: see [SECURITY.md](SECURITY.md) and the [code of conduct](CODE_OF_CONDUCT.md).

## Open source, and what is built on it

This repository is open source: the code is under the [MIT license](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), as each user chooses, and the documentation under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). What has been published under these licenses stays available under them.

Both code licenses also allow closed-source and paid products. So anyone, the maintainer included, may build and sell closed-source apps on NibKeep's engine, with the code that you contributed in it, and without paying you or asking again. They must keep the copyright and license notices. These rights are the same for everyone: you may do the same with the maintainer's code.

You keep the copyright to what you contribute, and sign no agreement that gives it away. If you would not want your work in a closed-source product, please do not contribute code here. We would rather you knew this before you start than found out later.
