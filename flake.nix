{
  description = "Extract huge archives in place, needing free space only for the contents";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  inputs.nixpkgs-darwin-intel.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";

  outputs = {
    self,
    nixpkgs,
    nixpkgs-darwin-intel,
  }: let
    systems = [
      "x86_64-linux"
      "aarch64-linux"
      "x86_64-darwin"
      "aarch64-darwin"
    ];

    forAllSystems = nixpkgs.lib.genAttrs systems;
  in {
    packages = forAllSystems (
      system: let
        # Nixpkgs 26.11 dropped Intel macOS. Use the last supported branch
        # for that target alone.
        nixpkgsForSystem =
          if system == "x86_64-darwin" then nixpkgs-darwin-intel else nixpkgs;
        pkgs = nixpkgsForSystem.legacyPackages.${system};
        pkgsUnfree = import nixpkgsForSystem {
          inherit system;
          config.allowUnfreePredicate = pkg: pkgs.lib.getName pkg == "hatchzip";
        };

        hatchzip = pkgs.callPackage ./packaging/nix/package.nix {
          src = self;
        };

        hatchzip-rar = pkgsUnfree.callPackage ./packaging/nix/package.nix {
          src = self;
          enableRar = true;
        };
      in {
        default = hatchzip;
        inherit hatchzip hatchzip-rar;
      }
    );

    checks = forAllSystems (system: {
      hatchzip = self.packages.${system}.hatchzip;
    });

    apps = forAllSystems (
      system: let
        packages = self.packages.${system};
        mkApp = drv: {
          type = "app";
          program = "${drv}/bin/hatchzip";
          inherit (drv) meta;
        };
        hatchzip = mkApp packages.hatchzip;
      in {
        default = hatchzip;
        inherit hatchzip;

        hatchzip-rar = mkApp packages.hatchzip-rar;
      }
    );
  };
}
