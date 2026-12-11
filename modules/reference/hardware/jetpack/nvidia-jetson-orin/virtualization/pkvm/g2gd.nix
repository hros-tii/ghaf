# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# g2gd: this VM's one g2g process (the pKVM mailbox is one per VM). The same
# daemon runs in every VM that uses g2g, and nothing else in the VM touches
# /dev/pkvm-g2g.
#
#   Out: apps ask for a service on another VM through /run/g2gd/apps.sock,
#        with g2g-rs/include/g2gd.h (no library). Who may: group g2g-apps.
#   In:  peer VMs ask for the services in ghaf.g2gd.services; g2gd connects
#        to that service's local socket and tells it which VM is asking.
#
# Only the VMs in this VM's g2g peers file are ever talked to, both ways.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  g2gRs = pkgs.callPackage ./g2g-rs { };
  cfg = config.ghaf.g2gd;
in
{
  imports = [ ./g2g-access.nix ];

  options.ghaf.g2gd = {
    services = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        llm = "/run/g2g-llm/sessions.sock";
      };
      description = "Services this VM offers to its g2g peers: name -> the service's local unix socket.";
    };
    extraGroups = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Groups g2gd needs to reach the services' sockets.";
    };
  };

  config = {
    users.groups.g2g-apps = { };
    users.users.g2gd = {
      isSystemUser = true;
      group = "g2g-apps"; # the apps socket's group
      extraGroups = [ "g2g" ] ++ cfg.extraGroups; # /dev/pkvm-g2g, /dev/open-dice0, the peers file
    };

    systemd.services.g2gd = {
      description = "g2gd: guest-to-guest services between VMs";
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        ExecStart = lib.concatStringsSep " " (
          [ "${g2gRs}/bin/g2gd" ] ++ lib.mapAttrsToList (name: path: "-S ${name}=${path}") cfg.services
        );
        User = "g2gd";
        Group = "g2g-apps";
        SupplementaryGroups = [ "g2g" ] ++ cfg.extraGroups;
        RuntimeDirectory = "g2gd";
        RuntimeDirectoryMode = "0750";
        Restart = "always";
        RestartSec = 2;
        PrivateNetwork = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        ProtectProc = "invisible";
      };
    };
  };
}
