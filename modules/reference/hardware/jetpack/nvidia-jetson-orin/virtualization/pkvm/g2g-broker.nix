# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# g2g-broker: this VM's one g2g process (the pKVM mailbox is one per VM). Apps
# open channels through its socket, /run/g2g-broker/broker.sock, with
# g2g-rs/include/g2g-broker.h: no g2g library, no access to /dev/pkvm-g2g.
# Who may use it: the members of group g2g-apps. It can only reach the peers
# in this VM's g2g whitelist.
{ pkgs, ... }:
let
  g2gRs = pkgs.callPackage ./g2g-rs { };
in
{
  imports = [ ./g2g-access.nix ];

  users.groups.g2g-apps = { };
  users.users.g2g-broker = {
    isSystemUser = true;
    group = "g2g-apps"; # the socket's group
    extraGroups = [ "g2g" ]; # /dev/pkvm-g2g, /dev/open-dice0, the peers file
  };

  systemd.services.g2g-broker = {
    description = "g2g broker: guest-to-guest channels for this VM's apps";
    wantedBy = [ "multi-user.target" ];
    serviceConfig = {
      ExecStart = "${g2gRs}/bin/g2g-broker";
      User = "g2g-broker";
      Group = "g2g-apps";
      SupplementaryGroups = [ "g2g" ];
      RuntimeDirectory = "g2g-broker";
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
}
