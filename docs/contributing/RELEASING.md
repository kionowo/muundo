# Releasing

A release is one tag. `git tag v0.1.0 && git push origin v0.1.0` runs
`.github/workflows/release.yml`, which builds everything, checks that it
installs and runs, and then publishes every package with the same version.
The PyPI client, `muundo-client`, is published by its own workflow on the
same tag, `.github/workflows/pypi-client.yml`, and the Homebrew tap is
updated by `homebrew.yml`: `release.yml` starts both, on the tag, once
everything else succeeded (see below). Nothing is published by hand.

## Before the tag

1. **One version everywhere.** `Cargo.toml` (`[workspace.package]`),
   `pyproject.toml`, and each SDK: `sdks/python/pyproject.toml`,
   `sdks/typescript/package.json`, `sdks/rust/Cargo.toml`, `sdks/java/pom.xml`,
   `sdks/csharp/Muundo.Client.csproj`. The workflow's first job refuses a tag
   any of them disagrees with.
2. **The changelog.** `CHANGELOG.md` has a `## X.Y.Z — YYYY-MM-DD` section;
   it becomes the release notes word for word.
3. **A dry run.** Actions → `release` → *Run workflow*, `publish` unticked. It
   builds the five platforms, imports the wheels under the oldest and newest
   Python, packages every crate from its own tarball and runs the SDK
   conformance suite against a real server. Publishing starts only from a run
   where all of that is green.

## Linux: glibc 2.28 and later

The two Linux archives (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`)
are built inside `quay.io/pypa/manylinux_2_28_*` (AlmaLinux 8, glibc 2.28),
pinned by digest in `scripts/release/linux.sh`. They run on any Linux with
glibc 2.28 or newer: RHEL, AlmaLinux and Rocky 8 and later, Debian 10 and
later, Ubuntu 20.04 and later. They link nothing but glibc and libgcc_s.

The release refuses to regress: after each Linux build,
`scripts/release/linux.sh check <target>` reads every `GLIBC_x.y` symbol
version the three binaries need (`objdump -T`) and fails when one is newer
than 2.28, then runs `muundo analyze` on `examples/` inside that AlmaLinux 8
image. The Python wheels are `manylinux_2_28` too (maturin, `wheels` job).

## Reproducible binaries

A release binary can be rebuilt from its tag, by anyone, to the same bytes.
The release builds with:

- **One toolchain, exactly**: Rust `1.99.1`, release.yml's `RUST_TOOLCHAIN`.
  Every job of the release uses it, the wheels included. Moving it is a
  change to that line.
- **`--locked`**: the crates of `Cargo.lock`, nothing newer.
- **No path of the build machine**: `scripts/release/build.sh` remaps the
  workspace to `/muundo` and the cargo home to `/cargo`, in the Rust code
  (`--remap-path-prefix`) and in the grammars' C (`-ffile-prefix-map`; the
  tree-sitter runtime's asserts carry `__FILE__`).
- **`SOURCE_DATE_EPOCH`**: the tagged commit's time.
- **Deterministic archives** (`scripts/release/archive.py`): entries sorted,
  every mtime `SOURCE_DATE_EPOCH`, owner and group 0 without names, fixed
  modes, no name or time in the gzip header; zip entries likewise.

And proves it on every run: each platform is built twice, the second time
from another directory with another cargo home, and the `reproducible` job
compares the two archives byte for byte (`scripts/release/compare.sh`, the
hash of every file is in its log). A difference fails the release for every
platform named in the job's `REPRODUCIBLE`, which is all five.

| Target | Byte-reproducible | What else must be the same |
|---|---|---|
| `x86_64-unknown-linux-gnu` | yes, gated | nothing: the compiler, linker and glibc are the pinned image's; any x86_64 host with docker |
| `aarch64-unknown-linux-gnu` | yes, gated | nothing: the pinned image; any arm64 host with docker |
| `x86_64-apple-darwin` | yes, gated | the runner image's Xcode and SDK (`macos-15-intel`): the SDK version is written into the binary |
| `aarch64-apple-darwin` | yes, gated | the runner image's Xcode and SDK (`macos-15`); the linker's ad-hoc signature is a hash of the content |
| `x86_64-pc-windows-msvc` | yes, gated | the runner image's MSVC (`windows-2022`), and its checkout's line endings (git's `core.autocrlf=true` there); `/Brepro` replaces the PE timestamp with a hash |

The Linux binaries are the ones anyone can rebuild anywhere; the macOS and
Windows ones are reproducible on the same runner image, which GitHub moves
over time.

### Rebuilding a Linux release

With docker, on an x86_64 host for `x86_64-unknown-linux-gnu` (an arm64 host
for `aarch64-unknown-linux-gnu`). The checkout must keep the repository's
line endings: the binaries carry a digest of the sources.

    git clone -c core.autocrlf=false https://github.com/kionowo/muundo
    cd muundo
    git checkout v0.1.0
    RUST_TOOLCHAIN=1.99.1 bash scripts/release/linux.sh build x86_64-unknown-linux-gnu
    sha256sum target/x86_64-unknown-linux-gnu/release/{muundo,muundo-server,muundo-mcp}

    # The released binaries, to compare with:
    curl -fsSLO https://github.com/kionowo/muundo/releases/download/v0.1.0/muundo-0.1.0-x86_64-unknown-linux-gnu.tar.gz
    tar xzf muundo-0.1.0-x86_64-unknown-linux-gnu.tar.gz
    sha256sum muundo-0.1.0-x86_64-unknown-linux-gnu/muundo*

The three hashes match. Take `RUST_TOOLCHAIN` from the tag's
`.github/workflows/release.yml`. To rebuild the archive itself, put the
release's `THIRD-PARTY-LICENSES.md` beside `LICENSE` and `NOTICE` and run

    SOURCE_DATE_EPOCH=$(git log -1 --format=%ct) \
      python3 scripts/release/archive.py muundo-0.1.0-x86_64-unknown-linux-gnu x86_64-unknown-linux-gnu

whose `.sha256` is the release's.

## The grammars muundo patches

`muundo-tree-sitter-typescript`, `muundo-tree-sitter-kotlin-ng` and
`muundo-tree-sitter-arkts` are versioned `<upstream>-muundo.<n>`: upstream's
version, then muundo's patch number as a pre-release. `0.23.2-muundo.1` is
upstream's 0.23.2 with muundo's first patch.

- **A new patch of a vendored grammar takes the next number**, `-muundo.2`,
  in the grammar's `Cargo.toml` and in its exact pin in the workspace
  `Cargo.toml` (`version = "=0.23.2-muundo.2"`). A newer upstream starts
  again at `-muundo.1` under upstream's number. The release's first job
  refuses any other shape, and a pin that is not the grammar's own version.
- **Never `+muundo.N`.** Build metadata is ignored by Cargo and by
  crates.io: `1.1.0+muundo.1` and `1.1.0+muundo.2` are one version to them,
  so a pin cannot tell them apart and crates.io refuses the second as
  already published. A pre-release is part of the version: crates.io keeps
  each one, and an exact pin selects it. That a pre-release sorts before
  upstream's release does not matter: the crate has muundo's name, and
  nothing asks for it but an exact pin.

Every other grammar and the tree-sitter runtime are pinned exactly too,
`=x.y.z` in `[workspace.dependencies]`. `cargo package` copies those
requirements into the published `muundo-core`, so a given muundo-core builds
the grammars it names whatever the consumer's lock, and its `build.rs` reads
them back from that manifest where there is no workspace `Cargo.lock`: they
are what `grammar_versions` reports and what keys the parse cache. Moving a
grammar is therefore a muundo change, never a consumer's `cargo update`: edit
the pin, let a build update `Cargo.lock` and `fuzz/Cargo.lock`, and the test
`build_identity::tests::the_workspace_pins_every_grammar_at_the_locked_version`
fails until the pin and the lock agree.

## What the publish needs

Publishing jobs run in the GitHub environment `release`. Give it **required
reviewers**: every publish then waits for one person to approve it after the
builds pass, which is the last moment a release can still be stopped. A
version published to any of these registries cannot be deleted, only yanked
or deprecated.

| Registry | What the environment or the registry holds |
|---|---|
| crates.io | secret `CARGO_REGISTRY_TOKEN`, a token scoped to publishing |
| PyPI `muundo` | no secret: a *trusted publisher* on the project naming this repository, the workflow `release.yml` and the environment `release` |
| PyPI `muundo-client` | no secret: a *trusted publisher* on the project naming this repository, the workflow `pypi-client.yml` and the environment `release` |
| npm `@muundo/client` | the npm organisation `muundo`, and secret `NPM_TOKEN`: a granular token with read and write on the scope `@muundo`, allowed to publish without a one-time code, valid 90 days at most (renew it before a release). npm plans to stop such tokens from publishing in early 2027: move to a trusted publisher, below |
| NuGet `Muundo.Client` | no secret: a *trusted publishing* policy on nuget.org (owner Kionowo) naming this repository, the workflow `release.yml` and the environment `release`, for `Muundo.Client`; the job trades its OIDC token for a key that lives about an hour (`NuGet/login`, user `kionowo`) |
| Maven Central `dev.muundo` | the namespace `dev.muundo` verified on central.sonatype.com (a DNS TXT record on `muundo.dev`); secrets `MAVEN_CENTRAL_USERNAME` and `MAVEN_CENTRAL_PASSWORD` (a Central user token), `MAVEN_GPG_PRIVATE_KEY` and `MAVEN_GPG_PASSPHRASE` (its public key on a keyserver) |
| Go | nothing: the workflow pushes the tag `sdks/go/vX.Y.Z` and asks the module proxy for it |
| GitHub release | nothing: the workflow's own token |
| Homebrew tap `kionowo/homebrew-muundo` | REPOSITORY secret `HOMEBREW_TAP_DEPLOY_KEY` (not a `release` environment secret: `homebrew.yml` runs outside that environment), the private half of a deploy key with write access on the tap only |

**The chain.** The last job of `release.yml`, `chain`, runs on a tag push
only, and only when every publish job and the GitHub release succeeded. With
its own `GITHUB_TOKEN` (`actions: write`; a token may start
`workflow_dispatch` runs) it dispatches, on the tag,
`pypi-client.yml` (`publish=true`) and `homebrew.yml` (`tag=<the tag>`). They
are dispatched, not triggered by `workflow_run`: such a run executes on
`main`, and the `release` environment accepts deployments from tags `v*`
only, so PyPI's trusted publisher (`pypi-client.yml` + environment
`release`) would be refused. Run on the tag, the publish job is in tag
context. The client still waits for its own approval of `release`.

**A release that is partly out.** If one publish job fails after others went
out, rerun that failed job (*Re-run failed jobs*, never *Re-run all jobs*,
which would dispatch the client and the tap a second time) once its cause is
fixed: when it succeeds,
`chain` runs. A job that cannot be fixed in time is recovered by hand
instead: *pypi-client* → *Run workflow*, **with the tag selected as the
branch/tag** and `publish` ticked (from a branch it refuses to publish);
*Update Homebrew tap* → *Run workflow* on the tag (the `tag` input defaults
to it).

### npm without a token

npm drops a trusted publisher that has not published within two days of its
creation, so create it when a release is ready to be tagged, not before. As an
owner of the package, with npm 11.15 or later:

    npm login
    npm trust github @muundo/client --repo kionowo/muundo --file release.yml --env release --allow-publish

npm asks for a second factor. The workflow needs no change: npm uses the
trusted publisher first and `NPM_TOKEN` only if that fails. Once a release has
gone out this way (`npm trust list @muundo/client`), delete the secret and its
line in `release.yml`, revoke the token, and in the package's settings choose
*Require two-factor authentication and disallow tokens*.

## Two PyPI projects, two workflows

PyPI's trusted publishing lets one workflow run create **one** new project;
a second one fails with "Non-user identities cannot create new projects". So
the engine's wheels (`muundo`) are published by `release.yml` and the
client (`muundo-client`) by `pypi-client.yml`, which builds `sdks/python`
itself from the released commit. Each project has its own *pending publisher* on
<https://pypi.org/manage/account/publishing/>: owner `kionowo`, repository
`muundo`, environment `release`, and the workflow file of that project. A
reusable workflow cannot stand in: PyPI matches the top-level workflow file.
`pypi-client.yml` is dispatched on the tag by `release.yml`'s `chain` job
after every publish job succeeded: a PyPI version is uploaded once, so the
client never goes out alone from a release that failed. It then waits for
its own approval of the `release` environment. It also runs by hand
(*Run workflow* on the tag), building only unless `publish` is ticked, and it
publishes only from a tag.

## Six new crates, one run

crates.io lets an account publish a burst of new crates (about five) and then
one more every ten minutes, and a first release is six: the three grammars,
`muundo-core`, `muundo-cli` and `muundo-client`. `muundo-server` and
`muundo-mcp` are `publish = false`: they reach users in the release archives. The `publish-crates`
job therefore runs `scripts/release/publish-crates.sh` instead of
`cargo publish --workspace`:

- it publishes one crate at a time **in dependency order**, read from
  `cargo metadata` (`--list` prints the order and publishes nothing);
- a crate **already published at that version is skipped**, so a rerun of the
  workflow resumes where the last one stopped;
- on a **429** it waits until the time crates.io names (ten minutes when it
  names none) and tries the same crate again, for at most 90 minutes
  (`MUUNDO_PUBLISH_BUDGET`, in seconds) before it fails, with the job limited
  to two hours;
- any other failure stops the run at once.

A crate is never published twice, so a rerun after a failure is safe. Once
the first release is out, the limit matters much less: new versions of
existing crates have a larger burst and a shorter wait.

## Homebrew

`homebrew.yml` is dispatched on the tag by `release.yml`'s `chain` job and renders the formula of
`kionowo/homebrew-muundo` (`scripts/release/render-formula.sh`: the version and
the SHA-256s of the macOS and Linux archives, read from the `.sha256` files of
the release) and pushes it over SSH. It needs the secret
`HOMEBREW_TAP_DEPLOY_KEY`, a repository secret (not one of the `release`
environment's, which this workflow does not enter): the private half of a
deploy key with write access on the tap and nowhere else. It is started by
the `chain` job, not by the release itself: a release created with the
workflow's own `GITHUB_TOKEN` starts no other workflow. *Update Homebrew tap*
also runs by hand (on the tag, or with a `tag` input); a rerun changes
nothing when the formula is already current. It runs only when the whole
release run succeeded: if a later publish job fails after the archives are on
the release, rerun that job (its success runs `chain`) or run *Update
Homebrew tap* by hand. A pre-release tag leaves the tap as it is.

## After

- The documentation site deploys from `main` (`docs.yml`); the install
  commands it shows are the ones above.
- A release that went wrong is not overwritten. Yank the crate
  (`cargo yank`), yank the PyPI release, deprecate the npm version, unlist the
  NuGet one, and tag the next patch.

## The licence travels with every package

Apache-2.0 asks that `LICENSE` and `NOTICE` go with a redistributed work. The
repository root holds the originals; each published package carries a copy,
which a change to the root must update in step:

| Package | Where the copy goes |
|---|---|
| crates `muundo-core`, `muundo-cli`, `muundo-client` (`muundo-server` and `muundo-mcp` keep their copies, though they are not published) | the crate's directory, packaged by cargo |
| the three grammar crates | their own MIT `LICENSE`, untouched |
| PyPI `muundo` | wheel and sdist, `license-files` in `pyproject.toml` |
| PyPI `muundo-client` | `sdks/python`, `license-files` |
| npm `@muundo/client` | `sdks/typescript`, `files` |
| NuGet `Muundo.Client` | the package root, `Muundo.Client.csproj` |
| Maven `dev.muundo` | `META-INF/` of the jar, `sdks/java/pom.xml` |
| Go module | `sdks/go`, beside `go.mod` |
| the release archives | `scripts/release/archive.py` |

## The embedded viewer

`muundo view` carries [Elili](https://github.com/kionowo/elili), built elsewhere
and committed under `cli/assets/elili-view/`. To move to another release:

    scripts/release/vendor-elili.sh v0.1.0

It rebuilds the viewer from that tag and rewrites its version, checksum and
notices; a test compares the checksum. The `third-party` job adds those notices
to the licences of the crates.

## Third-party licences

Each archive carries `NOTICE` and `THIRD-PARTY-LICENSES.md` beside `LICENSE`: every crate
the three binaries link, on any of the five platforms, under its licence, with
the licence's text. The release's `third-party` job writes it with
`cargo about` from `about.toml` (the licences accepted) and `about.hbs` (the
page). A crate under a licence `about.toml` does not list fails that job, and
nothing is built: add the licence there only once it has been read. To see the
page before a release:

    cargo install cargo-about --version 0.9.3 --features cli --locked
    cargo about generate --locked about.hbs -o THIRD-PARTY-LICENSES.md

