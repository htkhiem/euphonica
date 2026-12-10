{
  description = "Euphonica";

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
  };

  outputs =
    {
      self,
      nixpkgs,
    }:
    let
      linuxSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      darwinSystems = [
        "aarch64-darwin"
      ];

      allSystems = linuxSystems ++ darwinSystems;

      eachSystem =
        systems: f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs { inherit system; }));
    in
    {
      packages = eachSystem linuxSystems (pkgs: rec {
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

      formatter = eachSystem allSystems (pkgs: pkgs.nixfmt-tree);

      devShells =
        (eachSystem linuxSystems (pkgs: {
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
                devSchemas = pkgs.runCommand "euphonica-dev-schemas" { nativeBuildInputs = [ pkgs.glib.dev ]; } ''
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
        }))
        // (eachSystem darwinSystems (pkgs: {
          default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              meson
              pkg-config
              rustc
            ];
          };
        }));
    };
}
