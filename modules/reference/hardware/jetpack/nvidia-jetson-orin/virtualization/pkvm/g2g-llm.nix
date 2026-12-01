# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# The LLM of the GPU VM for app VMs, over g2g, without HTTP.
#
#   role = "server": the GPU VM. g2g-llm-server keeps the model on the GPU and
#                    answers g2g-llm requests: a prompt with at most one image
#                    or video. Nothing else is reachable, not even a port.
#   role = "client": an app VM. g2g-llm-ask, run by its users (group g2g).
#
# The model is not in the image: put model.gguf and mmproj.gguf in
# /var/lib/g2g-llm, and the server starts as soon as mmproj.gguf appears.
# Not used together with g2g-cuda.nix: the g2g mailbox is one per VM.
role:
{
  lib,
  pkgs,
  ...
}:
let
  g2gLlm = pkgs.callPackage ./g2g-llm { };
  state = "/var/lib/g2g-llm";
in
{
  imports = [ ./g2g-access.nix ];

  config = lib.mkMerge [
    (lib.mkIf (role == "server") {
      # ffmpeg/ffprobe decode video for llama.cpp; also handy for tests.
      environment.systemPackages = [ pkgs.ffmpeg ];

      users.groups.g2g-llm = { };
      users.users.g2g-llm = {
        isSystemUser = true;
        group = "g2g-llm";
        extraGroups = [
          "g2g"
          "video" # the Jetson GPU: /dev/nvmap, /dev/nvhost-*
        ];
        home = state;
      };
      systemd.tmpfiles.rules = [ "d ${state} 0750 g2g-llm g2g-llm -" ];

      systemd.services.g2g-llm = {
        description = "LLM for app VMs over g2g, on this VM's GPU";
        wantedBy = [ "multi-user.target" ];
        unitConfig.ConditionPathExists = [
          "${state}/model.gguf"
          "${state}/mmproj.gguf"
        ];
        path = [ pkgs.ffmpeg ];
        # The Jetson driver's libcuda.so.1.
        environment.LD_LIBRARY_PATH = "/run/current-system/sw/lib";
        serviceConfig = {
          ExecStart = "${g2gLlm}/bin/g2g-llm-server -m ${state}/model.gguf -j ${state}/mmproj.gguf";
          User = "g2g-llm";
          Group = "g2g-llm";
          SupplementaryGroups = [
            "g2g"
            "video"
          ];
          Restart = "on-failure";
          RestartSec = 5;
          # Media from app VMs is untrusted and decoded here (stb_image,
          # ffmpeg): no network, no writes outside the state directory.
          PrivateNetwork = true;
          ProtectSystem = "strict";
          ReadWritePaths = [ state ];
          ProtectHome = true;
          PrivateTmp = true;
          NoNewPrivileges = true;
        };
      };
      # Start the server when the model has been downloaded.
      systemd.paths.g2g-llm = {
        wantedBy = [ "multi-user.target" ];
        pathConfig.PathExists = "${state}/mmproj.gguf";
      };
    })

    (lib.mkIf (role == "client") {
      environment.systemPackages = [ g2gLlm.client ];
      users.users.ghaf.extraGroups = [ "g2g" ];
    })
  ];
}
