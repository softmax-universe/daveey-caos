{
  # The image tests/caosd-fork-store runs on: what prod/caosd-fork's pack.sh and
  # offsite.sh get on a host (pack.nix, offsite.nix) and what their tests use
  # besides. No /worker: the test compiles one and adds it as a layer.
  description = "caos tests/caosd-fork-store - the tools of the git store scripts";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    {
      packages = builtins.listToAttrs (
        map
          (
            system:
            let
              pkgs = import nixpkgs { inherit system; };
            in
            {
              name = system;
              value.caosImage = pkgs.dockerTools.buildLayeredImage {
                name = "caos-test-caosd-fork-store";
                tag = "latest";
                contents = [
                  pkgs.age
                  pkgs.bash
                  pkgs.coreutils
                  pkgs.diffutils
                  pkgs.e2fsprogs # chattr
                  pkgs.findutils
                  pkgs.gawk
                  pkgs.gitMinimal
                  pkgs.gnugrep
                  pkgs.gnused
                  pkgs.gnutar
                  pkgs.util-linux # flock
                  pkgs.zstd
                ];
                config.Env = [
                  "PATH=/bin"
                  "TMPDIR=/tmp"
                ];
              };
            }
          )
          [
            "x86_64-linux"
            "aarch64-linux"
          ]
      );
    };
}
