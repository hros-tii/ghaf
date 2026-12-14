# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# The LLM of the GPU VM for app VMs, over g2g, without HTTP.
#
#   role = "server": the GPU VM. Its g2gd (g2gd.nix) offers the service
#     "llm" and hands every session to:
#     g2g-llm.service              the router (Rust, ./g2g-rs): passes each
#                                  VM's sessions to that VM's worker. No g2g,
#                                  no GPU, no model.
#     g2g-llm-worker-<vm>.service  one per client VM in ghaf.g2gLlm.clients:
#                                  its own user, its own copy of the model on
#                                  its own CUDA context, no g2g. VMs are served
#                                  in parallel and never share a process or a
#                                  GPU context. Each worker runs up to
#                                  ghaf.g2gLlm.parallel of its VM's requests
#                                  at once, batched on its one model copy.
#   role = "client": an app VM. g2g-llm-ask, run by its users (group
#     g2g-apps), asks for "llm" through the VM's g2gd (g2gd.nix): apps
#     never touch /dev/pkvm-g2g, and several can ask at once.
#
# The model is not in the image: put model.gguf and mmproj.gguf in
# /var/lib/g2g-llm, and the workers start as soon as mmproj.gguf appears.
# Every worker loads its own copy, so GPU memory grows with the client count.
# Each client VM must also be in the GPU VM's g2g peers file.
# Not used together with g2g-cuda.nix, which opens /dev/pkvm-g2g itself.
role:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  g2gLlm = pkgs.callPackage ./g2g-llm { };
  g2gRs = pkgs.callPackage ./g2g-rs { };
  state = "/var/lib/g2g-llm";
  inherit (config.ghaf.g2gLlm) clients parallel;
  workerUser = vm: "g2g-llm-w-${vm}";
  sandbox = {
    PrivateNetwork = true;
    ProtectSystem = "strict";
    ProtectHome = true;
    PrivateTmp = true;
    NoNewPrivileges = true;
    # Other users' processes are hidden: a worker cannot see the others.
    # (Not ProcSubset=pid: the Tegra CUDA driver reads /proc/device-tree.)
    ProtectProc = "invisible";
  };
in
{
  imports = [ ./g2gd.nix ];

  options.ghaf.g2gLlm.clients = lib.mkOption {
    type = lib.types.listOf (lib.types.strMatching "[a-z0-9-]{1,20}");
    default = [ "admin-vm" ];
    description = "Client VMs that may ask the GPU VM's LLM; each gets its own worker.";
  };

  options.ghaf.g2gLlm.parallel = lib.mkOption {
    type = lib.types.ints.between 1 8;
    default = 2;
    description = ''
      Requests from one client VM that its worker answers at once. They share
      the worker's one copy of the model; each has its own context, so the
      KV cache grows with this number.
    '';
  };

  config = lib.mkMerge [
    (lib.mkIf (role == "server") {
      # ffmpeg/ffprobe decode video for llama.cpp; also handy for tests.
      environment.systemPackages = [ pkgs.ffmpeg ];

      users.groups.g2g-llm = { };
      users.users = {
        # The router: neither g2g nor the GPU.
        g2g-llm = {
          isSystemUser = true;
          group = "g2g-llm";
        };
      }
      # The workers: the GPU, but no g2g. Group g2g-llm lets them read the
      # model and reach the router's socket.
      // lib.genAttrs (map workerUser clients) (_: {
        isSystemUser = true;
        group = "g2g-llm";
        extraGroups = [ "video" ]; # the Jetson GPU: /dev/nvmap, /dev/nvhost-*
      });
      systemd.tmpfiles.rules = [ "d ${state} 0750 g2g-llm g2g-llm -" ];

      # g2gd reaches the router's sessions socket through group g2g-llm; the
      # router still takes sessions only from the g2gd user (SO_PEERCRED).
      ghaf.g2gd = {
        services.llm = "/run/g2g-llm/sessions.sock";
        extraGroups = [ "g2g-llm" ];
      };

      systemd.services = {
        g2g-llm = {
          description = "LLM for app VMs over g2g: the router";
          wantedBy = [ "multi-user.target" ];
          serviceConfig = sandbox // {
            ExecStart = lib.concatStringsSep " " (
              [ "${g2gRs}/bin/g2g-llm-router -d g2gd" ] ++ map (vm: "-w ${vm}=${workerUser vm}") clients
            );
            User = "g2g-llm";
            Group = "g2g-llm";
            # /run/g2g-llm/sessions.sock: g2gd connects here.
            # /run/g2g-llm/workers.sock: the workers (group g2g-llm) connect here.
            RuntimeDirectory = "g2g-llm";
            RuntimeDirectoryMode = "0750";
            Restart = "always";
            RestartSec = 2;
          };
        };
      }
      // lib.listToAttrs (
        map (vm: {
          name = "g2g-llm-worker-${vm}";
          value = {
            description = "LLM for app VMs over g2g: the worker for ${vm}";
            after = [ "g2g-llm.service" ];
            unitConfig.ConditionPathExists = [
              "${state}/model.gguf"
              "${state}/mmproj.gguf"
            ];
            path = [ pkgs.ffmpeg ];
            environment = {
              # The Jetson driver's libcuda.so.1.
              LD_LIBRARY_PATH = "/run/current-system/sw/lib";
              # The kernels are built for sm_87: nothing to JIT or cache.
              CUDA_CACHE_DISABLE = "1";
            };
            # Media from the VM is untrusted and decoded here (stb_image,
            # ffmpeg): no network, no g2g, nothing writable.
            serviceConfig = sandbox // {
              ExecStart = "${g2gLlm}/bin/g2g-llm-worker -n ${vm} -p ${toString parallel} -m ${state}/model.gguf -j ${state}/mmproj.gguf";
              User = workerUser vm;
              Group = "g2g-llm";
              SupplementaryGroups = [ "video" ];
              Restart = "always";
              RestartSec = 5;
            };
          };
        }) clients
      );

      # Start each worker when the model has been downloaded.
      systemd.paths = lib.listToAttrs (
        map (vm: {
          name = "g2g-llm-worker-${vm}";
          value = {
            wantedBy = [ "multi-user.target" ];
            pathConfig.PathExists = "${state}/mmproj.gguf";
          };
        }) clients
      );
    })

    (lib.mkIf (role == "client") {
      environment.systemPackages = [ g2gLlm.client ];
      users.users.ghaf.extraGroups = [ "g2g-apps" ];
    })
  ];
}
