{
  sources ? import ./npins,
  pkgs ? import sources.nixpkgs { },
}:
pkgs.rustPlatform.buildRustPackage {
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
    wrapProgram $out/bin/bpm       --prefix PATH : ${pkgs.lib.makeBinPath [ pkgs.pulseaudio ]}
  '';
  meta = {
    description = "Keyboard-only Linux terminal audio mixer and JSON CLI for PipeWire";
    mainProgram = "bpm";
    platforms = pkgs.lib.platforms.linux;
  };
}
