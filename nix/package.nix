# The maitred binary and its plugins. The ios-sim plugin gets jq on its PATH; xcrun comes
# from the system, as it must: it finds the selected Xcode.
{ lib, rustPlatform, makeWrapper, jq, src }:
let
  manifest = lib.importTOML "${src}/Cargo.toml";
in
rustPlatform.buildRustPackage {
  pname = "maitred";
  inherit (manifest.package) version;
  inherit src;
  cargoLock.lockFile = "${src}/Cargo.lock";
  nativeBuildInputs = [ makeWrapper ];

  postInstall = ''
    install -Dm755 ${src}/plugins/ios-sim $out/share/maitred/plugins/ios-sim
    wrapProgram $out/share/maitred/plugins/ios-sim --prefix PATH : ${lib.makeBinPath [ jq ]}
  '';

  meta = {
    description = "Seats agents' simulators and builds on a Mac by a fixed number of slots";
    homepage = "https://github.com/mikitahimpel/maitred";
    license = lib.licenses.mit;
    platforms = lib.platforms.darwin;
    mainProgram = "maitred";
  };
}
