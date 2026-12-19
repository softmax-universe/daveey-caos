{
  # std/go-runtime: the image a COMPILED Go worker runs on when it is not
  # resident: git (with its smart-HTTP helpers), coreutils (`timeout`), bash and
  # CA certificates, and nothing else. No Go toolchain, no build cache.
  #
  # THERE IS NO /worker HERE. A tool's expression compiles its worker with
  # std/go-build and std/image-with-worker adds the binary as a layer of this
  # image, so the program is part of the image and of its hash, and a job
  # EXECS a prebuilt binary (~3ms) instead of `go run` compiling and linking
  # in a fresh container (~0.5s). design/suite-speed/NOTES.md, night 2.
  #
  # NOT RESIDENT, on purpose: this image declares no CAOS_RESIDENT, so a worker
  # on it exits with its job as a script on std/go does, and `w.Serve` is plain
  # `w.Main`. A resident worker is baked onto std/resident-runtime or
  # std/llm-step-runtime instead.
  #
  # The environment is std/go's where a program can observe it: PATH, the CA
  # bundle (Go trusts nothing without it) and TMPDIR. The Go toolchain's
  # variables (GOCACHE, GOFLAGS, ...) are gone with the toolchain: a tool that
  # shelled out to `go` is not a candidate for this image.
  description = "caos std/go-runtime - the non-resident image a compiled Go worker is baked onto";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      forSystem =
        system:
        let
          pkgs = import nixpkgs { inherit system; };
        in
        pkgs.dockerTools.buildLayeredImage {
          name = "caos-go-runtime";
          tag = "latest";
          # No Entrypoint: runnerd forces `/bin/caos runner`, which execs the
          # baked /worker. gitMinimal includes the smart-HTTP remote helpers.
          contents = [
            pkgs.bash
            pkgs.coreutils
            pkgs.gitMinimal
            pkgs.cacert
          ];
          config = {
            Env = [
              "PATH=/bin"
              "TMPDIR=/tmp"
              "SSL_CERT_FILE=/etc/ssl/certs/ca-bundle.crt"
            ];
          };
        };
    in
    {
      packages = builtins.listToAttrs (
        map
          (system: {
            name = system;
            value = {
              caosImage = forSystem system;
            };
          })
          [
            "x86_64-linux"
            "aarch64-linux"
          ]
      );
    };
}
