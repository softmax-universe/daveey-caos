{
  # The ONE nixpkgs pin for apple/. Every image here (images/*) is a flake
  # that declares `inputs.nixpkgs`, and caos' flake-builder places this lock
  # beside it (`--lock:@=DEEP-DEPS/flake.lock`), as std does with the root
  # lock. Move the pin with caos' flake-update tool, and every image follows.
  #
  # This flake has no outputs of its own: it exists to be locked.
  description = "caos-apple: the nixpkgs pin for every image in apple/";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }: { };
}
