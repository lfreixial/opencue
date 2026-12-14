# Contributing

Thanks for helping! Bug reports from real hardware are the most valuable contribution: please use the
issue templates, which ask for `opencue devices` output and the daemon log.

## Building

```sh
cargo build --release
cargo test
cargo fmt --all && cargo clippy --all-targets -- -D warnings   # CI runs both
```

Run the daemon in the foreground with detailed logs (stop the service first):

```sh
systemctl --user stop opencue
RUST_LOG=debug ./target/release/opencue daemon
```

Handy tools:

- `cargo run --example probe -- cc` reads a Commander Core's status, then hands it back to hardware mode.
- `cargo run --example preview -- out/` renders every LCD and Nexus screen to PNGs.
- `opencue-gui --screenshot <page> file.png` renders a GUI page off-screen (pages: dashboard, cooling,
  lighting, lcd, nexus, settings).

## Adding a device

1. Add a driver in `crates/opencue-core/src/devices/` that talks to the device through `hidraw::HidDevice`.
   Keep it to protocol only; scheduling, config and rendering live elsewhere.
2. Register its USB ids and HID interface in `devices::discover`.
3. Add a worker in `crates/opencue/src/daemon.rs` (see `run_mm700` for a small example). A worker should
   return an error on any I/O problem; the manager reopens the device with backoff.
4. Every driver needs a `restore_hardware_mode`, so the device falls back to safe built-in behaviour
   when OpenCUE stops.

Fan control must fail safe: never let a pump stop, and run at 100% when a temperature is unknown.

## Commits

[Conventional Commits](https://www.conventionalcommits.org/): `feat(gui): …`, `fix(core): …`, `docs: …`.

## Releasing

1. **Actions → Prepare release → Run workflow**, choosing **patch** (only fixes), **minor** (new
   features) or **major** (breaking changes). It opens a `chore(release): X.Y.Z` PR that bumps the
   version in `Cargo.toml`, the crates' `opencue-core` dependency and `Cargo.lock`
   (`scripts/bump-version.sh` does the same locally).
2. **Merge that PR.** *Tag release* then tags the merge commit `vX.Y.Z`, and *Release* builds the
   Linux binaries and publishes the release with GitHub's notes: the PRs merged since the last
   release, titled "OpenCUE vX.Y.Z". Edit the notes on the release page if you want. To leave a
   PR out of the notes (housekeeping such as an AUR bump), give it the `skip-release-notes`
   label; `.github/release.yml` sets what's left out.

Pushing a `vX.Y.Z` tag yourself still works too, as long as `Cargo.toml` already has that version.
To rebuild a release whose build failed, run **Release** by hand with its tag.
