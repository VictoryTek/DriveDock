# Evaluates the module's `shares` option. Run: nix-instantiate --eval --strict nix/tests/shares.nix
# Prints `true` on success; throws on failure.
let
  nixpkgs = (builtins.fromJSON (builtins.readFile ../../flake.lock)).nodes.nixpkgs.locked;
  src = builtins.fetchTarball {
    url = "https://github.com/NixOS/nixpkgs/archive/${nixpkgs.rev}.tar.gz";
    sha256 = nixpkgs.narHash;
  };
  pkgs = import src { system = "x86_64-linux"; };
  lib = pkgs.lib;
  self.packages.x86_64-linux.default = pkgs.hello;
  module = import ../module.nix self;
  eval = shares: lib.evalModules {
    modules = [
      module
      {
        options = {
          assertions = lib.mkOption { type = lib.types.listOf lib.types.unspecified; default = [ ]; };
          fileSystems = lib.mkOption { type = lib.types.attrsOf lib.types.unspecified; default = { }; };
          environment.systemPackages = lib.mkOption { type = lib.types.listOf lib.types.unspecified; default = [ ]; };
          services = lib.mkOption { type = lib.types.attrsOf lib.types.unspecified; default = { }; };
          boot = lib.mkOption { type = lib.types.attrsOf lib.types.unspecified; default = { }; };
          security = lib.mkOption { type = lib.types.attrsOf lib.types.unspecified; default = { }; };
        };
      }
      { config = { _module.args.pkgs = pkgs; programs.drivedock = { enable = true; inherit shares; }; }; }
    ];
  };
  failed = shares: map (a: a.message) (lib.filter (a: !a.assertion) (eval shares).config.assertions);

  good = (eval {
    media = { device = "//nas/media"; fsType = "cifs"; credentialsFile = "/etc/drivedock/credentials/media.cred"; options = [ "ro" ]; };
    data = { device = "nas:/export"; fsType = "nfs"; mountPoint = "/srv/data"; };
  }).config;
in
assert good.fileSystems."/mnt/media".device == "//nas/media";
assert good.fileSystems."/mnt/media".options == [ "credentials=/etc/drivedock/credentials/media.cred" "ro" "_netdev" "nofail" "nosuid" "nodev" ];
assert good.fileSystems."/srv/data".options == [ "_netdev" "nofail" "nosuid" "nodev" ];
assert lib.all (a: a.assertion) good.assertions;
assert builtins.length (failed { a = { device = "x:/y"; fsType = "nfs"; mountPoint = "/home"; }; }) == 1;
assert builtins.length (failed { a = { device = "x:/y"; fsType = "nfs"; mountPoint = "/"; }; }) == 1;
assert builtins.length (failed { a = { device = "x:/y"; fsType = "nfs"; mountPoint = "rel"; }; }) == 1;
assert builtins.length (failed { a = { device = "x:/y"; fsType = "nfs"; credentialsFile = "/etc/c"; }; }) == 1;
assert builtins.length (failed { a = { device = "//x/y"; fsType = "cifs"; credentialsFile = "${pkgs.hello}/c"; }; }) == 1;
assert builtins.length (failed { a = { device = "x:/y"; fsType = "nfs"; mountPoint = "/mnt/../home"; }; }) == 1;
assert builtins.length (failed {
  a = { device = "x:/y"; fsType = "nfs"; mountPoint = "/mnt/s"; };
  b = { device = "x:/z"; fsType = "nfs"; mountPoint = "/mnt/s"; };
}) == 1;
true
