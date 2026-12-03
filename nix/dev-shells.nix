# The shell behind `nix develop`: the Rust toolchain from nixpkgs for
# iterating with `cargo build` and `cargo test`, the tools rewind calls to
# build input images, and the guest it boots, so `cargo run -- run ...`
# works from a checkout exactly as the packaged command does.
{
  pkgs,
  kernel,
  guest,
  nixseparatedebuginfod2,
  gdb,
}:
let
  inherit (pkgs) lib;
  isLinux = pkgs.stdenv.hostPlatform.isLinux;
  bootImage = kernel.bootImage or "vmlinux";
in
{
  default = pkgs.mkShell (
    {
      packages = [
        pkgs.cargo
        pkgs.rustc
        pkgs.rustfmt
        pkgs.clippy
        pkgs.pkg-config
        pkgs.gnutar
        pkgs.cpio
        pkgs.python3
      ]
      ++ lib.optionals isLinux [ pkgs.erofs-utils ];

      REWIND_KERNEL = "${kernel}/${bootImage}";
      REWIND_INITRD = "${guest.initrd}/initrd";
      REWIND_KERNEL_DEBUG = "${kernel.debug}";
    }
    // lib.optionalAttrs (nixseparatedebuginfod2 != null) {
      REWIND_DEBUGINFOD = lib.getExe nixseparatedebuginfod2;
    }
    // lib.optionalAttrs (gdb != null) {
      REWIND_GDB = "${gdb}/bin/gdb";
    }
  );

  # `nix develop .#fuzz`: cargo-fuzz, for the fuzz targets in fuzz/ (see
  # fuzz/README.md). cargo-fuzz passes rustc unstable flags, which
  # nixpkgs' stable rustc takes only with RUSTC_BOOTSTRAP, so that is set
  # here and in no other shell.
  fuzz = pkgs.mkShell {
    packages = [
      pkgs.cargo
      pkgs.rustc
      pkgs.rustfmt
      pkgs.cargo-fuzz
    ];

    RUSTC_BOOTSTRAP = "1";
  };
}
