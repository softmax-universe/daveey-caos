# What every runner machine of the fork's own server shares: the AWS region of its
# secrets, and a private binary cache in its own account. The server fills the cache
# (tofu/README.md, "A new revision"), so that a new machine downloads its system
# instead of compiling caos for many minutes while jobs wait.
{ lib, ... }:
{
  caos.secretsRegion = "us-west-2";

  nix.settings = {
    substituters = lib.mkForce [
      "s3://daveey-caos-767406518141?region=us-west-2"
      "https://cache.nixos.org"
    ];
    # The cache's key is made once at setup (tofu/README.md). Until then nothing from
    # the private cache is accepted.
    trusted-public-keys = lib.mkForce (
      [ "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=" ]
      ++ lib.optional (builtins.pathExists ./nix-cache.pub) (lib.trim (builtins.readFile ./nix-cache.pub))
    );
  };
}
