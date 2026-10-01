{
  description = "bpm — keyboard-only Linux terminal audio mixer and scriptable JSON CLI for PipeWire with PulseAudio fallback.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          package = pkgs.rustPlatform.buildRustPackage {
            pname = "bpm";
            version = "0.1.0";
            src = pkgs.lib.fileset.toSource {
              root = ./.;
              fileset = pkgs.lib.fileset.unions [
                ./Cargo.toml
                ./Cargo.lock
                ./src
                ./themes
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.rustPlatform.bindgenHook
              pkgs.makeWrapper
            ];
            buildInputs = [ pkgs.pipewire ];
            postInstall = ''
              install -Dm644 themes/gruvbox.default.theme $out/share/bpm/themes/gruvbox.default.theme
              wrapProgram $out/bin/bpm \
                --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.pulseaudio ]}
            '';
            meta = {
              description = "Keyboard-only Linux terminal audio mixer and JSON CLI for PipeWire";
              mainProgram = "bpm";
              platforms = pkgs.lib.platforms.linux;
            };
          };
        in
        {
          default = package;
          bpm = package;
        }
      );

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.default}/bin/bpm";
          meta.description = "Launch the bpm terminal audio mixer";
        };
      });

      checks = forAllSystems (pkgs: {
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            pkgs.rustfmt
            pkgs.git
            pkgs.pkg-config
            pkgs.clang
            pkgs.pipewire
            pkgs.pulseaudio
            pkgs.makeWrapper
            pkgs.nixfmt
          ];
          LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
          buildInputs = [ pkgs.pipewire ];
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
