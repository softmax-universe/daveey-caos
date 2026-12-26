{
  # images/swift: a script-worker image (same /worker contract as caos
  # std/bash) whose userland adds the swift.org Linux toolchain, so a script
  # can cross-compile Swift for Apple platforms against an SDK copied from a
  # Mac. It holds no SDK and no rule: rules/* curry their scripts onto it and
  # take the SDK as an argument.
  #
  # The toolchain is the official Ubuntu 24.04 tarball, patched with
  # autoPatchelfHook to run on Nix's glibc. Its clang drives the link, but
  # with nixpkgs' upstream lld as ld64.lld (see installPhase), so no Apple
  # binaries are needed here; the SDK is supplied by the caller. Version
  # matches the Swift that built the SDK (6.3.2) so the SDK's .swiftinterface files
  # parse.
  description = "caos-apple images/swift: bash script worker + Swift 6.3.2 Linux toolchain + upstream lld";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };
      version = "6.3.2";

      swift = pkgs.stdenv.mkDerivation {
        pname = "swift-toolchain";
        inherit version;
        src = pkgs.fetchurl {
          url = "https://download.swift.org/swift-${version}-release/ubuntu2404/swift-${version}-RELEASE/swift-${version}-RELEASE-ubuntu24.04.tar.gz";
          hash = "sha256-gnsuk1tSQlBocp0ncUjyhrN4hiMSmdcfkTa8/9cIQzk=";
        };
        nativeBuildInputs = [ pkgs.autoPatchelfHook ];
        buildInputs = with pkgs; [
          stdenv.cc.cc.lib
          zlib
          # lld and FoundationXML link libxml2.so.2; libxml2 >= 2.14 is
          # .so.16, so prefer the 2.13 line where nixpkgs still has it.
          (pkgs.libxml2_13 or libxml2)
          curl
          libedit
          ncurses
          sqlite
          libuuid
          util-linux.lib
        ];
        # lldb / sourcekit pull python and friends we do not need; anything
        # left unresolved is reported, not fatal.
        autoPatchelfIgnoreMissingDeps = true;
        dontConfigure = true;
        dontBuild = true;
        dontStrip = true;
        installPhase = ''
          runHook preInstall
          mkdir -p $out
          cp -a usr/. $out/
          rm -rf $out/bin/lldb* $out/lib/liblldb* $out/lib/python* $out/local \
                 $out/bin/sourcekit-lsp $out/bin/repl_swift
          # clang's driver picks ld64.lld for Darwin targets via -fuse-ld=lld,
          # looking in its own bin/ first. Point that at UPSTREAM lld: the
          # toolchain's own lld refuses ("This version of lld does not
          # support linking for platform macOS"). Naming it here, rather than
          # passing --ld-path, keeps clang aware that the linker is lld, so it
          # emits -platform_version and -arch.
          ln -sf ${pkgs.lld}/bin/ld64.lld $out/bin/ld64.lld
          runHook postInstall
        '';
      };

      workerRoot = pkgs.runCommand "swift-worker-root" { } ''
        mkdir -p $out
        install -m 755 ${./worker} $out/worker
      '';
    in
    {
      packages.${system} = {
        inherit swift;
        caosImage = pkgs.dockerTools.buildLayeredImage {
          name = "caos-apple-swift";
          tag = "latest";
          contents = [
            workerRoot
            swift
            pkgs.bash
            pkgs.coreutils
            pkgs.findutils
            pkgs.gnugrep
            pkgs.gnused
            pkgs.gnutar
            pkgs.xz
            pkgs.gzip
            pkgs.zstd
            pkgs.jq
            pkgs.file
          ];
          config.Env = [
            "PATH=/bin"
            "HOME=/tmp"
          ];
        };
      };
    };
}
