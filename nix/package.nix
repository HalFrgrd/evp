{
  lib,
  rustPlatform,
  pkg-config,
  libghostty-vt,
  gitRev ? "unknown",
}:
let
  cargoToml = builtins.fromTOML (builtins.readFile ../Cargo.toml);
in
rustPlatform.buildRustPackage {
  pname = cargoToml.package.name;
  version = cargoToml.package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../.cargo
      ../build.rs
      ../README.md
      ../src
      ../assets/fonts
      ../assets/vhs-themes.json
      ../examples/test.tape
      ../evp_helper_tool
      ../xtask
    ];
  };

  cargoLock = {
    lockFile = ../Cargo.lock;
    outputHashes = {
      "libghostty-vt-0.2.1" = "sha256-ffy31O/vKSRGKiUQDlrtdd39SxDXjs51idF+XMtG5sA=";
      "termina-0.3.3" = "sha256-2ZT+kdr/WdSvkDwaX+lKqs04Ppt1xRJ7cKCzNw4rNIY=";
    };
  };

  nativeBuildInputs = [
    pkg-config
  ];

  buildInputs = [
    libghostty-vt
  ];

  cargoBuildFlags = [
    "--package"
    "evp"
    "--bin"
    "evp"
  ];

  # Integration tests spawn interactive shells inside a real PTY, which is
  # restricted inside the Nix build sandbox; run a CLI smoke check instead.
  doCheck = false;
  doInstallCheck = true;

  VERGEN_GIT_SHA = gitRev;

  preConfigure = ''
    rm -rf assets/libghostty
    mkdir -p assets/libghostty/lib assets/libghostty/include assets/libghostty/share/pkgconfig
    ln -s "${libghostty-vt.dev}/lib/libghostty-vt.a" assets/libghostty/lib/libghostty-vt.a
    ln -s "${libghostty-vt.dev}/include/ghostty" assets/libghostty/include/ghostty
    ln -s "${libghostty-vt.dev}/lib/pkgconfig/libghostty-vt-static.pc" assets/libghostty/share/pkgconfig/libghostty-vt-static.pc
  '';

  installCheckPhase = ''
    runHook preInstallCheck
    "$out/bin/evp" --version
    "$out/bin/evp" print-ref-script > "$TMPDIR/ref.tape"
    "$out/bin/evp" validate "$TMPDIR/ref.tape"
    runHook postInstallCheck
  '';

  meta = {
    description = "Run a VHS-format tape and produce demo GIFs or SVGs";
    homepage = "https://github.com/HalFrgrd/evp";
    license = lib.licenses.mit;
    mainProgram = "evp";
    platforms = lib.platforms.unix;
  };
}
