self:
{ config, lib, pkgs, ... }:

let
  cfg = config.programs.drivedock;
  package = self.packages.${pkgs.system}.default;

  # Never declared as a share. Mirrors the critical mounts the Rust side refuses to unmount.
  criticalMounts = [ "/" "/boot" "/usr" "/var" "/home" "/nix" "/nix/store" ];

  shareType = lib.types.submodule ({ name, config, ... }: {
    options = {
      device = lib.mkOption {
        type = lib.types.str;
        example = "//nas/media";
        description = "What to mount: `//server/share` for cifs, `server:/export` for nfs.";
      };
      fsType = lib.mkOption {
        type = lib.types.enum [ "cifs" "nfs" ];
        description = "Kernel filesystem type of the share.";
      };
      mountPoint = lib.mkOption {
        type = lib.types.str;
        default = "/mnt/${name}";
        defaultText = lib.literalExpression ''"/mnt/<name>"'';
        description = "Absolute path to mount the share at.";
      };
      credentialsFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "/etc/drivedock/credentials/media.cred";
        description = ''
          Root-only `username=`/`password=` file for a cifs share, as a string path
          outside the Nix store (DriveDock writes these to
          `/etc/drivedock/credentials/`). Passed to mount.cifs as `credentials=`.
        '';
      };
      options = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [ "ro" "uid=1000" ];
        description = "Extra mount options, added to `_netdev`, `nofail`, `nosuid` and `nodev`.";
      };
    };
  });

  assertionsFor = name: share: [
    {
      # "/" is checked apart: removeSuffix turns it into "", which is not in the list.
      assertion =
        lib.hasPrefix "/" share.mountPoint
        && !(lib.hasInfix ".." share.mountPoint)
        && share.mountPoint != "/"
        && !(builtins.elem (lib.removeSuffix "/" share.mountPoint) criticalMounts);
      message = "programs.drivedock.shares.${name}.mountPoint must be an absolute path without `..` and not a critical system mount (${lib.concatStringsSep ", " criticalMounts}).";
    }
    {
      assertion = share.credentialsFile == null || share.fsType == "cifs";
      message = "programs.drivedock.shares.${name}.credentialsFile only applies to cifs shares.";
    }
    {
      assertion = share.credentialsFile == null || !(lib.hasPrefix builtins.storeDir share.credentialsFile);
      message = "programs.drivedock.shares.${name}.credentialsFile must not be in the Nix store (it is world-readable).";
    }
  ];

  mountPoints = map (share: share.mountPoint) (lib.attrValues cfg.shares);

  fileSystemFor = share: {
    ${share.mountPoint} = {
      inherit (share) device fsType;
      options =
        lib.optional (share.credentialsFile != null) "credentials=${share.credentialsFile}"
        ++ share.options
        ++ [ "_netdev" "nofail" "nosuid" "nodev" ];
    };
  };
in
{
  options.programs.drivedock = {
    enable = lib.mkEnableOption "DriveDock, a GTK4/libadwaita drive and network share manager";

    shares = lib.mkOption {
      type = lib.types.attrsOf shareType;
      default = { };
      example = lib.literalExpression ''
        {
          media = {
            device = "//nas/media";
            fsType = "cifs";
            credentialsFile = "/etc/drivedock/credentials/media.cred";
          };
        }
      '';
      description = ''
        Network shares to mount declaratively, as `cifs`/`nfs` entries in
        `fileSystems`. Unlike the "permanently dock" fstab line DriveDock writes at
        runtime, these survive `nixos-rebuild`.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ package ];

    # DriveDock's local drive mount/unmount and fstab persistence goes through
    # UDisks2 D-Bus (Polkit-gated); its network share *discovery* goes through GVfs.
    # Both are hard runtime dependencies of the design - not optional
    # extras.
    services.udisks2.enable = true;
    services.gvfs.enable = true;

    # Network share mounting now goes through drivedock-mount-helper (a privileged
    # helper invoked via `pkexec`, gated by the Polkit action installed at
    # $out/share/polkit-1/actions/io.github.victorytek.DriveDock.policy - see
    # nix/package.nix) rather than GVfs. That helper execs mount.cifs/mount.nfs and
    # relies on the kernel's cifs/nfs filesystem support, which NixOS does not
    # enable by default in minimal configs - see nixpkgs'
    # nixos/modules/tasks/filesystems/cifs.nix.
    boot.supportedFilesystems.cifs = lib.mkDefault true;
    boot.supportedFilesystems.nfs = lib.mkDefault true;

    # Already true on most desktop NixOS configs transitively via
    # services.udisks2.enable, but made explicit here since network-share mounting
    # now depends on Polkit directly for its own action, not only transitively
    # through UDisks2.
    security.polkit.enable = lib.mkDefault true;

    assertions =
      lib.concatLists (lib.mapAttrsToList assertionsFor cfg.shares)
      ++ [{
        assertion = lib.unique mountPoints == mountPoints;
        message = "programs.drivedock.shares: two shares use the same mountPoint (${lib.concatStringsSep ", " mountPoints}).";
      }];
    fileSystems = lib.mkMerge (map fileSystemFor (lib.attrValues cfg.shares));
  };
}
