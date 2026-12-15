{
  sources ? import ./npins,
  pkgs ? import sources.nixpkgs { },
}:
pkgs.mkShell {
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
    pkgs.npins
  ];
  LIBCLANG_PATH = "${pkgs.libclang.lib}/lib";
  buildInputs = [ pkgs.pipewire ];
}
