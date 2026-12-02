{
  description = "Fjord CLI";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
    in
    {
      packages.${system}.default = pkgs.rustPlatform.buildRustPackage {
        pname = "fj";
        version = "0.8.4";
        src = ./.;

        buildInputs = [ pkgs.sqlite ];
        nativeCheckInputs = [ pkgs.git ];
        checkType = "debug";

        cargoLock = {
          lockFile = ./Cargo.lock;
          extraRegistries = {
            "sparse+https://rasterhub.com/api/packages/rasterstate/cargo/" =
              "https://rasterhub.com/api/packages/rasterstate/cargo/api/v1/crates";
          };
        };

        postPatch = ''
          substituteInPlace src/cli/editor.rs \
            --replace-fail '"/usr/bin/true"' '"${pkgs.coreutils}/bin/true"'
        '';
      };
    };
}
