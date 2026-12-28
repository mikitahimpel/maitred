# maitred and the plugins in plugins/, side by side in bin/, where maitred looks for them.
# xcrun comes from the system, as it must: it finds the selected Xcode.
{ lib, rustPlatform, src }:
let
  manifest = lib.importTOML "${src}/Cargo.toml";
in
rustPlatform.buildRustPackage {
  pname = "maitred";
  inherit (manifest.workspace.package) version;
  inherit src;
  cargoLock.lockFile = "${src}/Cargo.lock";

  meta = {
    description = "Locks for agents' heavy work on a Mac, by type and by the Mac's load";
    homepage = "https://github.com/mikitahimpel/maitred";
    license = lib.licenses.mit;
    platforms = lib.platforms.darwin;
    mainProgram = "maitred";
  };
}
