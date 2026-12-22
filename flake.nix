{
  description = "GammaBoard development shells";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    # Match the FORM package used by GammaLoop 0871704c06's development shell.
    gammaloop-nixpkgs.url = "github:NixOS/nixpkgs/02f5696b0e6097e589076d886b317b83ff0437d7";

    crane = {
      url = "github:ipetkov/crane";
      # inputs.nixpkgs.follows = "nixpkgs";
    };

    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.rust-analyzer-src.follows = "";
    };

    flake-utils.url = "github:numtide/flake-utils";

  };

  outputs = {
    self,
    nixpkgs,
    gammaloop-nixpkgs,
    crane,
    fenix,
    flake-utils,
    ...
  }:
    flake-utils.lib.eachDefaultSystem (system: let
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) lib;

      # CI installs the exact Rust release named in .rust-version
      # (.github/actions/rust-toolchain). Refuse to build a dev shell whose locked
      # fenix stable toolchain is a different release, so the two cannot drift.
      fenixStable = fenix.packages.${system}.stable;
      rustVersion = lib.fileContents ./.rust-version;
      lockedRustVersion = let
        url = fenixStable.manifest.pkg.rustc.target.${rustTarget}.url;
        version = builtins.match ".*/rustc-([0-9]+\\.[0-9]+\\.[0-9]+)-.*" url;
      in
        if version == null
        then throw "cannot read the Rust release from fenix's rustc URL ${url}"
        else builtins.head version;
      rustToolchain =
        if lockedRustVersion == rustVersion
        then fenixStable.toolchain
        else
          throw ''
            flake.lock pins fenix stable Rust ${lockedRustVersion}, but .rust-version
            (CI's toolchain) says ${rustVersion}. Change one so both name the same release.'';

      craneLib =
        (crane.mkLib nixpkgs.legacyPackages.${system}).overrideToolchain
        rustToolchain;

      # Host Rust target triple, e.g. x86_64-unknown-linux-gnu
      rustTarget = pkgs.stdenv.hostPlatform.rust.rustcTarget;

      # Env var name Cargo uses to pick the linker for this target
      cargoLinkerVar = "CARGO_TARGET_${lib.toUpper (lib.replaceStrings ["-"] ["_"] rustTarget)}_LINKER";

      # Force the "Nix cc wrapper" as both C compiler and Rust linker.
      nixCc = "${pkgs.stdenv.cc}/bin/cc";
      nixCxx = "${pkgs.stdenv.cc}/bin/c++";

      # Runtime library search path for locally-built binaries.
      runtimeLibPath = lib.makeLibraryPath [
        pkgs.python313
        pkgs.gmp
        pkgs.mpfr
        pkgs.libmpc
        pkgs.openssl
        pkgs.stdenv.cc.cc.lib
        pkgs.zlib
        "/run/opengl-driver"
      ];

      # Apptainer probes user namespaces by executing /bin/true. NixOS only
      # provides /bin/sh, so supply the conventional paths in a private mount
      # namespace for both image builds and execution, without changing the host.
      apptainerBin = pkgs.runCommand "apptainer-compat-bin" {} ''
        mkdir -p "$out"
        ln -s ${pkgs.coreutils}/bin/true "$out/true"
        ln -s ${pkgs.bash}/bin/bash "$out/bash"
        ln -s ${pkgs.bash}/bin/sh "$out/sh"
      '';
      apptainerCompat = pkgs.writeShellScriptBin "apptainer" ''
        set -eu
        # The packaged config binds /etc/localtime even on hosts without it.
        # Keep the image's timezone when there is no host timezone file to bind.
        if [ ! -e /etc/localtime ]; then
          export APPTAINER_NO_MOUNT="''${APPTAINER_NO_MOUNT:+$APPTAINER_NO_MOUNT,}/etc/localtime"
        fi
        if [ -x /bin/true ]; then
          exec ${pkgs.apptainer}/bin/apptainer "$@"
        fi
        exec ${pkgs.util-linux}/bin/unshare --user --map-root-user --mount \
          ${pkgs.bash}/bin/bash -eu -c '
            ${pkgs.util-linux}/bin/mount --make-rprivate /
            ${pkgs.util-linux}/bin/mount --bind ${apptainerBin} /bin
            exec ${pkgs.apptainer}/bin/apptainer "$@"
          ' apptainer "$@"
      '';

      mkDevShell = backend: craneLib.devShell {

        GAMMABOARD_BACKEND = backend;

        RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        GLIBC_TUNABLES = "glibc.rtld.optional_static_tls=10000";

        # Mirror the same hard overrides in the interactive shell.
        CC = nixCc;
        CXX = nixCxx;
        "${cargoLinkerVar}" = nixCc;
        RUSTFLAGS = "-C linker=${nixCc}";

        # Make libpython + libgmp/libmpfr/libmpc visible to local binaries.
        LD_LIBRARY_PATH = runtimeLibPath;
        DYLD_LIBRARY_PATH = runtimeLibPath;

        packages = (with pkgs; [
          just
          openssl
          gmp
          mpfr
          libmpc
          # Native build tools and Python process-worker dependencies.
          cmake
          ninja
          gnumake
          git
          curl
          wget
          cacert
          gnutar
          xz
          pkg-config
          patchelf
          openblas
          python313
          python313Packages.pip
          python313Packages.setuptools
          python313Packages.wheel
          python313Packages.packaging
          python313Packages.numpy
          cargo-nextest
          cargo-watch
          gfortran
          gcc
          uv
          rust-analyzer
          virtualenv
          postgresql
          apptainerCompat
          sqlx-cli
          nodejs
          python313Packages.six
          (pkgs.rustPlatform.buildRustPackage rec {
            pname = "clinnet";
            version = "0.1.8";
            src = pkgs.fetchCrate {
              inherit pname version;
              sha256 = "sha256-CbZBHbf+8bIkdiSI5LMFO2Qc3zDr9UEBEry+fZOuep8=";
            };
            cargoHash = "sha256-GTixU2ZJZVMrEWLOfWjEnXMVLG2+cpkPbJuNnkTuFfo=";
          })
        ]) ++ lib.optionals (backend == "gammaloop") [
          gammaloop-nixpkgs.legacyPackages.${system}.form
        ];
      };
    in {
      devShells = rec {
        base = mkDevShell "base";
        symbolica = mkDevShell "symbolica";
        gammaloop = mkDevShell "gammaloop";
        default = symbolica;
      };
    });
}
