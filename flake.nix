{
  description = "Donation widget (FDF) for Zelle receipts";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        flake-utils.follows = "flake-utils";
      };
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" ];
        };

        nativeBuildInputs = with pkgs; [
          rustToolchain
          cargo
          pkg-config
          dbus
          libxcb
        ];

        buildInputs = with pkgs; [
          openssl
          zlib
          libc
          gcc
        ];

      in
      {
        devShells.default = pkgs.mkShell {
          inherit nativeBuildInputs buildInputs;

          PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig";
          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
            pkgs.openssl
            pkgs.zlib
            pkgs.libxcb
          ];

          RUSTFLAGS = "-L ${pkgs.openssl.out}/lib -L ${pkgs.zlib}/lib";
          RUST_BACKTRACE = "1";

          OPENSSL_DIR = "${pkgs.openssl.dev}";
          OPENSSL_LIB_DIR = "${pkgs.openssl.out}/lib";
          OPENSSL_INCLUDE_DIR = "${pkgs.openssl.dev}/include";

          shellHook = ''
            echo "Rust version: $(rustc --version)"
            echo "Cargo version: $(cargo --version)"
            echo "OpenSSL: ${pkgs.openssl.version}"
            echo ""
            echo "  cargo build      - Build the project"
            echo "  cargo run        - Run the widget server"
            echo "  cargo check      - Check without building"
            echo "  cargo fmt        - Format code"
            echo "  cargo clippy     - Lint with clippy"
          '';
        };

        packages.default = pkgs.rustPlatform.buildRustPackage {
          pname = "donation-widget";
          version = "0.1.0";

          src = ./.;

          cargoLock.lockFile = ./Cargo.lock;

          inherit nativeBuildInputs buildInputs;

          env = {
            OPENSSL_DIR = "${pkgs.openssl.dev}";
            OPENSSL_LIB_DIR = "${pkgs.openssl.out}/lib";
            OPENSSL_INCLUDE_DIR = "${pkgs.openssl.dev}/include";
            PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig";
          };

          meta = with pkgs.lib; {
            description = "Donation widget (FDF) for Zelle receipts";
            license = licenses.mit;
            platforms = platforms.unix;
          };
        };

        apps.default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/donation-widget";
        };

        checks.default = self.packages.${system}.default;
      }
    );
}