{
  description = "Euphonica";

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";

    treefmt = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      treefmt,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      eachSystem =
        f:
        nixpkgs.lib.genAttrs systems (system: f (import nixpkgs { inherit system; }));

      treefmtEval = eachSystem (pkgs: treefmt.lib.evalModule pkgs ./treefmt.nix);
    in
    {
      packages = eachSystem (pkgs: rec {
        default = euphonica;
        euphonica = pkgs.euphonica.overrideAttrs (_: {
          version = (fromTOML (builtins.readFile ./Cargo.toml)).package.version;
          src = self;
          cargoDeps = pkgs.rustPlatform.importCargoLock {
            lockFile = ./Cargo.lock;
            allowBuiltinFetchGit = true;
          };
        });
      });

      formatter = eachSystem (
        pkgs: treefmtEval.${pkgs.stdenv.hostPlatform.system}.config.build.wrapper
      );

      checks = eachSystem (pkgs: {
        formatting =
          treefmtEval.${pkgs.stdenv.hostPlatform.system}.config.build.check
            self;
      });

      devShells = eachSystem (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.default ];

          GDK_PIXBUF_MODULE_FILE = pkgs.gnome._gdkPixbufCacheBuilder_DO_NOT_USE {
            extraLoaders = [
              pkgs.librsvg
              pkgs.webp-pixbuf-loader
            ];
          };

          shellHook =
            let
              devSchemas =
                pkgs.runCommand "euphonica-dev-schemas"
                  { nativeBuildInputs = [ pkgs.glib.dev ]; }
                  ''
                    schemas="$out/share/glib-2.0/schemas"

                    install -Dm 644 -t "$schemas" \
                      ${./data/io.github.htkhiem.Euphonica.gschema.xml}

                    glib-compile-schemas --strict "$schemas"
                  '';
            in
            ''
              export XDG_DATA_DIRS="${devSchemas}/share:$PWD/build/install/share''${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
            '';
        };
      });
    };
}
