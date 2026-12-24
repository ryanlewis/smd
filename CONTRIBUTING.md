# Contributing

Issues and pull requests are welcome. smd is a small personal project, so please open an issue to talk about a large change before starting on it.

Before opening a pull request, run:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org): `fix:`, `feat:`, `docs:`, `test:`, `refactor:`.
- A bug fix comes with a test that fails without it.
- A new dependency is pinned to an exact version (`=1.2.3`).
- smd is tested in [Ghostty](https://ghostty.org). Say which terminal you tried a change in.

## Fuzz tests

The tests named `fuzz_*` run the parsers and what they draw on made-up inputs. `cargo test` tries a few fixed ones. To try new ones for five minutes a test, one test at a time, run `SMD_FUZZ_SECS=300 cargo test --release fuzz_ -- --test-threads 1`. A failure prints the smallest input it found, for a test of its own, and a seed that runs it again: `SMD_FUZZ_SEED=<seed> cargo test fuzz_<name>`.

## Screenshot tests

The `screenshots` workflow opens each note in `tests/screenshots` with smd in [kitty](https://sw.kovidgoyal.net/kitty/), on a headless X server, and compares a screenshot of the window with the matching PNG in `tests/screenshots/reference`. This catches changes to how headings, diagrams, maths, images, code and tables are drawn that the unit tests cannot see. kitty and the DejaVu fonts are pinned in `tests/screenshots/install.sh`, and the window size, font and colours in `tests/screenshots/kitty.conf`.

A note can have two files next to it. `<note>.conf` holds kitty settings for that note only, such as `initial_window_width 50c` for a narrow window. Each line of `<note>.keys` is passed to `xdotool` once smd has settled, such as `key slash` or `type rain`, and the screenshot is taken once it settles again.

A screenshot fails when more than 100 pixels differ from its reference, and the run fails when a reference has no screenshot, as when its note was removed. The run then uploads a `screenshots` artifact holding, for each failed note, `<note>.png` (this run), `<note>.reference.png` and `<note>.diff.png`, which shows the changed pixels in red.

When a change is meant to alter the screenshots, make new references in CI, not on your own machine, whose fonts and graphics differ:

1. Push the change to a branch.
2. Run the `screenshots` workflow on that branch from the Actions tab with **update** ticked, or with `gh workflow run screenshots.yml --ref <branch> -f update=true`.
3. Once the run has passed, download the `screenshots` artifact (`gh run download <run id> -n screenshots -D tests/screenshots/reference`), check the images look right, and commit them.

The same applies when you change the pinned kitty or font version, or add a note to `tests/screenshots`.

To run the tests yourself on Debian or Ubuntu (this changes system fonts, so a container is best):

```sh
cargo build --locked --release
sudo tests/screenshots/install.sh
tests/screenshots/capture.sh target/release/smd /tmp/screenshots
tests/screenshots/compare.sh /tmp/screenshots
```
