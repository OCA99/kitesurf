# Contributing to Kitesurf

Thanks for your interest. Kitesurf is a proof-of-concept browser engine, and many
standards and behaviors are incomplete. Read the relevant code and its comments
before you assume a feature works.

## Read this first

We have limited review capacity. Opening a pull request does not oblige us to
review or merge it. We may close or defer it, ask for a smaller scope, or
implement the idea differently. Following this guide makes a pull request
eligible for review; it does not guarantee that it will be merged.

These rules apply to every open pull request, including drafts.

Focused bug fixes, web-compatibility fixes, reliability and performance
improvements, and documentation fixes are the most likely to be accepted.
Unrequested features, large rewrites, and unrelated cleanup are not.

Report bugs and propose features in
[issues](https://github.com/cloudflare/kitesurf/issues). Search existing issues
and the docs before you start.

## Open a pull request

Anyone can open a pull request. The Vouch workflow labels each one
`vouch:trusted` when the author is a bot, a collaborator with write access, or
on [`.github/VOUCHED.td`](.github/VOUCHED.td), and `vouch:unvouched` otherwise.

GitHub holds CI on a pull request from an external contributor's fork until a
maintainer approves its workflow runs, even when the author is vouched. For a
`vouch:unvouched` pull request, CI also fails until a maintainer adds the
`ci:approved` label. The pull request stays open in the meantime. A maintainer
may still close a pull request that does not follow this guide.

To become vouched:

1. **Open an issue.** For a bug, include a minimal reproduction, the expected
   result, and the actual result. For a feature or behavior change, describe the
   use case and the approach you have in mind.
2. **Wait for a maintainer to agree and vouch for you.** A maintainer adds your
   GitHub username to the vouched list in a pull request. A vouch removes the
   need for the `ci:approved` label, but a maintainer still approves each pull
   request's CI runs. It does not approve any code.
   Bots and collaborators with write access do not need an entry.
3. **Open a focused pull request** that links the issue. If you were already
   unvouched, a maintainer can add `ci:approved` to run CI while the vouch
   lands.

Authors explicitly blocked in the vouched list are denounced: their pull
requests are closed when they open or reopen them. Issues stay open to
everyone.

An unvouched pull request with no activity for 14 days is marked `stale` after
11 days and closed 3 days later.

## Agree on the problem and scope first

Features and intentional behavior changes need a maintainer to approve the
direction and scope in an issue before you write the code. Link that approval in
the pull request. Calling a behavior change a bug fix does not remove this
requirement, and agreeing that a problem exists does not approve every way of
fixing it.

For a substantial bug fix, link an issue in which maintainers confirmed the
failure and the intended behavior.

Once you are vouched, you can send a small fix for an obvious bug without a new
issue. Explain the defect and why the fix is small and safe. There is no
line-count cutoff: we judge the purpose and the behavior change, not the size of
the diff.

## Solve one problem per pull request

Split a pull request that fixes several independent problems, even when each fix
is useful. Count the underlying problems, not the linked issues; several reports
can describe one defect.

Include everything that one problem needs: the code, the tests, and any
documentation it changes. An adjacent cleanup, refactor, or second fix belongs in
its own pull request. If your change alters an invariant, update the comment
that states it in the same commit.

## Show that the change works

Explain how you established the problem, how you checked the fix, and what you
saw. Give the reproduction steps, the commands you ran, and their results. Say
what you could not check. "Tests pass" on its own does not show that a change
works.

Match the evidence to the change:

- **Behavior changes** need a focused test. Prefer a hermetic e2e test with
  inline markup over a new fixture route.
- **Rendering changes** need before and after screenshots. Attach them to the
  pull request; do not commit them.
- **Web-compatibility changes** should name the Web Platform Tests or sites they
  affect.

Run the checks that cover what you changed rather than every lane in the repo.

## Development setup

- Node.js 22, which CI uses.
- pnpm 9.15.4, pinned through `packageManager` in the root `package.json`. Run
  `corepack enable` to use it.
- Bazelisk, installed as `bazel`. Bazel builds and tests everything, and fetches
  its own Rust toolchains, wasm-bindgen, and binaryen.
- On macOS, the Apple developer tools and macOS SDK.
- On Linux, GCC with the libstdc++ development files (`sudo apt install g++`
  on Debian and Ubuntu). rules_rust links its host tools with `-lstdc++`, so
  without them the build stops at `cannot find -lstdc++`.
- Rust through rustup, only for editing vendored crate patches.
  `rust-toolchain.toml` pins `nightly-2026-05-14` with the
  `wasm32-unknown-unknown` target, the same nightly Bazel uses.

```bash
pnpm install --frozen-lockfile
pnpm run build
```

`pnpm run build` builds the wasm modules and loaded-worker bundles with Bazel
and copies them into the source tree. Run `pnpm run dev` to build and serve the
engine locally and `pnpm run test:e2e <substring>` for a focused e2e subset.

On a machine with little memory, cap Bazel in `.bazelrc.user`, which Git
ignores. The pinned Bazel 9 rejects the older `--local_ram_resources` and
`--local_cpu_resources` flags; use `--local_resources`:

```text
startup --host_jvm_args=-Xmx1g
common --local_resources=cpu=2 --local_resources=memory=2800 --jobs=2
```

Maintainers with a Cloudflare Access login can add `--config=bazelflare` to any
Bazel command to build on the same Linux x86-64 executors as CI and read
the cache main's CI writes. `bazel run` launches on the client. Log in
once with `cloudflared access login https://bazelflare.kitesurf.workers.dev`.
Everyone else builds locally, as above.

### Testing the native toolchain

Bazelflare uses Clang and lld from LLVM 22.1.8 with Chromium's Debian
Bullseye sysroot by default. Local Linux x86-64 and arm64 builds can opt
in with `--config=sysroot`. The first build downloads the LLVM release
(about 2 GB on x86-64). Native Apple Silicon builds keep the selected Apple
developer tools and macOS SDK. The wasm32 target still uses rust-lld.

```bash
bazel test --config=bazelflare //bazel/cc:sysroot_test //scripts/lint/rust-check:rust_check_test
bazel test --config=sysroot //bazel/cc:sysroot_test //scripts/lint/rust-check:rust_check_test
```

The manual C++ test checks the headers used during compilation and runs
the linked binary. The Rust test also exercises host build scripts.
The target sysroot does not supply the tools' own runtime libraries.
Bazelflare pins the generic Linux image by a digest-based name in
`bazel/bazelflare/BUILD.bazel`, so changing the loader, libraries or shell
changes remote action keys. Provision the new name before switching to it.
Local builds still use the host runtime, including the installed SDK on macOS.

Maintainers can select **Check native and remote Bazel builds from Apple
Silicon** when running the CI workflow manually. It checks both toolchains
on the same Mac, prepares the browser workspaces and WPT inventory locally,
and runs representative browser and WPT actions on Linux.

## Checks

Before you open a pull request, run:

```bash
pnpm run check
pnpm run test:e2e <file-substring>
```

Pass a file-name substring to `test:e2e` to run only the files you touched. For
Rust changes, also run `pnpm run test:rust` and `pnpm run lint:rust` (the Rust
gates as Bazel tests). CI runs
the build, the checks, the Rust host tests, the vitest suite, the e2e suite, the
Playwright and Puppeteer lanes, Test262 and the WPT expectations gate
(`scripts/wpt-ci.sh`). CI builds on bazelflare, except for a pull request from a
fork: GitHub gives its jobs no token to authenticate with, so they build on the
runner, which takes longer, and skip the e2e suite, the Playwright and Puppeteer
lanes, Test262 and the WPT gate, which main runs once the change merges.

Run `bazel test --config=bazelflare --test_output=all //tests/test262:gate`
to check native Boa, not the Wasm bridge. Bazel builds Boa's own tester
offline using its locked dependencies and the core's patched crate sources.
The Test262 archive must match the commit in Boa's `test262_config.toml`.
When updating Boa, update the two pins in `MODULE.bazel` together.
The gate compares each file with `tests/test262/expectations.txt`: `F` means
a known failure, `I` means ignored by Boa, and unlisted tests must pass.
Review differences before updating expectations, including unexpected passes.

Bazel fetches pinned archives for the browser suites. The Playwright and
Puppeteer actions use the upstream lockfiles to fetch npm tarballs, build
each workspace offline, and unpack a private copy for each spec. Update the
commit and checksum in `MODULE.bazel` together with the corresponding setup
script's tag. For WPT, `pnpm run wpt:setup --update` records the revision
and archive checksum. Bazel tries `deps.kitesurf.dev` first and falls back
to GitHub for the same revision. Both sources must match the pinned SHA-256.
GitHub can recompress a source archive without changing the commit. If a
checksum stops matching, verify the extracted tree against the pinned commit
before refreshing the checksum. The Bazel lanes do not use a developer's
local checkout of any of these suites.

## Commits

- Keep one reason in each commit. The commit body explains why the change is
  correct.
- Use a subject of the form `scope: lowercase imperative summary`, about 70
  characters long.
- Do not edit generated files by hand. Regenerate them from their source.
- AI assistance is optional. If you use it, understand and verify every line of
  the patch before you submit it.

## Review and closure

A maintainer may close a pull request that does not meet this guide before a full
review. A policy-based closure names the rule, points to the evidence, and says
how to fix it: for example, which independent changes to split or which check is
missing. Fix the problem and ask for reconsideration, or open focused replacement
pull requests that link the original.

If we decline a proposed fix but the report shows a real problem, we keep the
issue open for that problem. Feedback stays specific and civil, and it is about
the change, not about how it was written.

## Contributions and licensing

Unless you state otherwise, any contribution you submit for inclusion is licensed
under the Apache License, Version 2.0, as described in Section 5 of that license.

Every commit must carry a [Developer Certificate of Origin](https://developercertificate.org/)
sign-off. By adding it, you certify that you wrote the change or otherwise have
the right to submit it under the project's license. Add the line with
`git commit -s`, or add it to existing commits with `git rebase --signoff main`:

```text
Signed-off-by: Your Name <you@example.com>
```

The email must match the commit author. The DCO workflow checks every commit in a
pull request with `scripts/check-dco.mjs`.
