{
  description = "Extract huge archives in place, needing free space only for the contents";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs = {
    self,
    nixpkgs,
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
        pkgs = nixpkgs.legacyPackages.${system};
        pkgsUnfree = import nixpkgs {
          inherit system;
          config.allowUnfreePredicate = pkg: nixpkgs.lib.getName pkg == "hatchzip";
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
