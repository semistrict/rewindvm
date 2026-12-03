# The Rust builds' shared parts, built with crane rather than nixpkgs'
# buildRustPackage. crane splits a build in two: buildDepsOnly compiles a
# workspace's dependencies against a copy of the source with every crate
# of ours replaced by an empty one, so that derivation changes only with
# Cargo.lock and the manifests, and the package's own build starts from
# its target directory. A change to our sources then compiles our crates
# and nothing else, and CI's cache serves the dependencies.
#
# The workspace's sources, and the arguments its dependency build and its
# package build must agree on, are here, so the files that build the
# packages (nix/rewind.nix and nix/release.nix) cannot drift apart. The
# guest's init stays on buildRustPackage; nix/guest.nix says why.
{ pkgs, crane }:
let
  inherit (pkgs) lib;
  fs = lib.fileset;

  # VERSION, the one place a release's version is written.
  version = lib.fileContents ../VERSION;

  # buildDepsOnly runs cargo check before cargo build, for crane's clippy
  # and check derivations, which nothing here uses. Skipping it saves a
  # pass over every dependency. Every workspace's arguments carry it.
  skipCheck = {
    cargoCheckCommand = "true";
  };
in
rec {
  # crane over this nixpkgs, and over its static musl package set for the
  # release binary.
  craneLib = crane.mkLib pkgs;
  craneLibStatic = crane.mkLib pkgs.pkgsStatic;

  # Clippy, run by a package's own build rather than a check of its own.
  # cargo runs the workspace's crates, and only those, through
  # clippy-driver, which compiles them as rustc would and lints them on
  # the way, so the dependencies come from the dependency build unchanged
  # and nothing compiles twice. build.warnings fails the build on any
  # warning, rustc's or clippy's, without changing what is compiled, as
  # RUSTFLAGS would.
  clippy = {
    RUSTC_WORKSPACE_WRAPPER = "${pkgs.clippy}/bin/clippy-driver";
    CARGO_BUILD_WARNINGS = "deny";
  };

  # The engine's workspace without build directories. Only the rewind command
  # is built; it depends on every crate in the workspace.
  engine = skipCheck // {
    inherit version;
    strictDeps = true;
    src = fs.toSource {
      root = ../.;
      fileset = fs.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../clippy.toml
        (fs.difference ../crates (fs.maybeMissing ../crates/rewind-init/target))
      ];
    };
    cargoBuildExtraArgs = "-p rewind";
  };
}
