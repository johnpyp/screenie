# Contributing

## Setting up

[mise](https://mise.jdx.dev) installs Bazel, Rust for editor support and Cargo
maintenance, uv and act. With mise activated in your shell, run

```sh
mise install
```

screenie builds against GStreamer, PipeWire, xkbcommon, GBM and fontconfig (and needs
libclang for PipeWire's bindings), and records with GStreamer's plugins.

On Debian or Ubuntu:

```sh
sudo apt install build-essential pkg-config clang lld \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libpipewire-0.3-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libgbm-dev libfontconfig-dev libclang-dev \
  gstreamer1.0-plugins-good gstreamer1.0-plugins-bad \
  gstreamer1.0-plugins-ugly gstreamer1.0-libav gstreamer1.0-pulseaudio
```

On Arch:

```sh
sudo pacman -S --needed base-devel clang gstreamer gst-plugins-base-libs \
  libpipewire libxkbcommon-x11 mesa fontconfig \
  gst-plugins-good gst-plugins-bad-libs gst-plugins-ugly gst-libav gst-plugin-va
```

Build on Linux x86_64 or aarch64 with PipeWire 1.0 or newer. For Ubuntu 22.04,
`.github/actions/setup/pipewire-headers.sh /tmp/screenie-headers` prints a
`PKG_CONFIG_PATH` assignment to export before building. It keeps the older runtime ABI.

## Building and checking

```sh
bazel build //:screenie                     # the CLI and daemon
bazel run -c opt //:screenie -- --version   # optimized for daily use
bazel build //...                           # include examples and developer tools
bazel test //...                            # display-free tests
bazel test --config=check //...             # also run rustfmt and Clippy in the same build
bazel test //crates/screenie-config/...     # just one crate
bazel build --config=clippy //...
bazel build --config=fmt //...              # check Rust formatting
bazel run //bazel:buildifier_check          # check Bazel files
mise run fmt                                # format Bazel, Rust and Python
mise run test:e2e                           # run the headless Sway suite
```

GitHub Actions runs the Rust checks in one Bazel invocation so they share
compiled dependencies. Only `main` writes the caches. Changes to dependencies
or packaging also build both Linux archives on `main`, letting release tags
reuse optimized builds. Run Package manually on `main` to refresh those caches
or download both archives. Each package run tests the archive on its target CPU.

Without mise, install [Bazelisk](https://github.com/bazelbuild/bazelisk) as
`bazel`. Bazel downloads the pinned Rust and Python toolchains. If mise is installed
but inactive, prefix commands with `mise exec --`.

The executable is `bazel-bin/crates/screenie/screenie`. The next command replaces
an idle daemon from another build. Use `-c opt` for interactive work and benchmarks.
`bazel build //:dist` builds with thin LTO and one codegen unit, then writes the
archive and checksum under `bazel-bin/dist/`. `bazel test //tools:dist_test`
also checks the installed files and runs the packaged binary.

The [end-to-end tests](tests/e2e/README.md) need local desktop software, so they run
on request. `tools/session.sh` starts a headless session for manual testing.

## Changing the build

- Each workspace member has a `BUILD.bazel` with its library or binary, unit tests
  and any examples. Declare embedded assets in `compile_data` and runtime fixtures
  in `data`. Use `bazel query //...` to list the targets.
- Edit Rust dependencies and features in Cargo manifests and update `Cargo.lock`
  with Cargo. `rules_rs` reads these directly, including the GPUI patches. A new
  crate needs its own BUILD file, loading `all_crate_deps` from
  `@crates//<package-name>:data.bzl`. Use `aliases()` for renamed dependencies.
- Python dependencies live in `pyproject.toml`. Run `uv lock` after editing it
  and add the corresponding `@screenie_pypi//...` targets to the consuming rules.
- Commit `MODULE.bazel.lock` updates from `bazel build //...` alongside dependency
  changes. CI uses `--lockfile_mode=error`. Keep `.bazelversion` and the Bazel pin
  in `mise.toml` aligned.
- Native libraries, headers and pkg-config are provided by the system. Run
  `bazel clean` after replacing them in place. The Nix package uses nixpkgs'
  Rust builder and the same Cargo lockfile. Use `nix develop` for that environment
  and `nix build .#screenie` to check the flake.
