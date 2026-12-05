# Nix packaging

HatchZip provides a Nix flake for building and running the CLI. The flake is the
canonical packaging definition and the path used to test Nix builds.

The flake pins the Nixpkgs 26.05 Darwin branch for Intel Macs, the last
Nixpkgs branch to support that target. Linux and Apple Silicon use the
unstable pin.

`package.nix` is kept as a reusable derivation that takes `src` and `version` as
arguments. It contains the build and installation logic, including shell
completions, the `hz` symlink and the man page.

## nixpkgs

When submitting HatchZip to nixpkgs, the package definition must be maintained
separately in nixpkgs.

nixpkgs does not allow import-from-derivation (IFD), so it cannot import
`package.nix` from the fetched upstream source or read its `Cargo.toml` and
`Cargo.lock` during evaluation. Instead, the nixpkgs expression should carry its
own copy of the package definition, using `fetchFromGitHub` for the source and
`cargoHash` for Cargo dependencies.

The nixpkgs expression can be based directly on `package.nix`, keeping the build
and installation logic consistent between both definitions. The nixpkgs package
should use an explicit version and source hash.

Before submitting:

1. nixpkgs needs a maintainer for a new package: add yourself to
   `maintainers/maintainer-list.nix` in a first commit
   (`maintainers: add xevrion`), then set
   `maintainers = with lib.maintainers; [ xevrion ];`.
2. Read nixpkgs' CONTRIBUTING, including its policy on disclosing automated or
   AI assistance in commits.
3. Commit as `hatchzip: init at <version>` and open the PR with their template.

When updating the nixpkgs package, update its `version`, source `hash` and
`cargoHash`. These hashes are independent of the upstream flake: the source hash
verifies the fetched source, while `cargoHash` verifies the vendored Cargo
dependencies.
