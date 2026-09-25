# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# NVIDIA Jetson Orin Profile
#
# This profile configures Ghaf for NVIDIA Jetson Orin hardware (AGX, NX).
#
# VM Configuration on Jetson:
# ===========================
# Enabled VMs:
# - Net VM (netvmBase exported for composition)
# - Admin VM (adminvmBase exported for composition)
#
# Disabled VMs (architectural reasons):
# - GUI VM: GPU passthrough not supported, desktop runs natively on host (COSMIC)
# - Audio VM: Audio hardware directly accessible from host
# - IDS VM: Resource constraints on embedded platform
# - App VMs: No GUI VM means no Waypipe, apps run on host or via Docker
#
# Both netvmBase and adminvmBase are exported for composition needs.
#
{
  config,
  lib,
  pkgs,
  inputs,
  ...
}:
let
  cfg = config.ghaf.profiles.orin;
  hostGlobalConfig = config.ghaf.global-config;
  # `/nix-path-registration` is no longer replayed on the device.
  #
  # Non-verity images now have their Nix DB populated at image build time (see
  # sdimage.nix), and on verity `/` is tmpfs with a read-only dm-verity store, so
  # there is nothing to register and nothing that could GC or rebuild it.
  #
  # `ghaf.partitioning.verity` may be absent when the partitioning modules are not
  # imported, hence attrByPath -- same approach as
  # modules/common/security/audit/rules/host.nix.
  storeIsReadOnly = lib.attrByPath [ "ghaf" "partitioning" "verity" "enable" ] false config;

  espContents = config.system.build.mkESPContents or null;
  espDtb = config.system.build.espDeviceTree or null;
  espDtbPath = "${espDtb}/padded.dtb";
  regenerateEsp = espContents != null && espDtb != null;

  ensureSystemProfile = pkgs.writeShellApplication {
    name = "ghaf-ensure-system-profile";
    runtimeInputs = [ pkgs.coreutils ];
    text = ''
      profile=/nix/var/nix/profiles/system
      current_system=$(readlink -f /run/current-system)
      generation_link=/nix/var/nix/profiles/system-1-link

      if [ -z "$current_system" ] || [ ! -e "$current_system" ]; then
        echo "Current system closure is unavailable" >&2
        exit 1
      fi

      if [ -L "$profile" ] && [ "$(readlink -f "$profile")" = "$current_system" ]; then
        exit 0
      fi
    ''
    + lib.optionalString (!storeIsReadOnly) ''

      # nixos-rebuild expects this tag. Only on a writable store; on verity /etc
      # is not somewhere we want to start writing tags.
      touch /etc/NIXOS
    ''
    + ''

      mkdir -p /nix/var/nix/profiles
      ln -sfn "$current_system" "$generation_link"
      ln -sfn system-1-link "$profile"
    '';
  };
in
{
  _file = ./orin.nix;

  options.ghaf.profiles.orin = {
    enable = lib.mkEnableOption "the basic Nvidia Orin config";

    # Net VM base configuration for profiles to extend
    netvmBase = lib.mkOption {
      type = lib.types.unspecified;
      readOnly = true;
      description = ''
        Orin Net VM base configuration.
        Profiles can extend this with extendModules if customization needed.
      '';
    };

    # Admin VM base configuration for profiles to extend
    adminvmBase = lib.mkOption {
      type = lib.types.unspecified;
      readOnly = true;
      description = ''
        Orin Admin VM base configuration.
        Profiles can extend this with extendModules if customization needed.
      '';
    };

    # GPU VM base configuration for profiles to extend
    gpuvmBase = lib.mkOption {
      type = lib.types.unspecified;
      readOnly = true;
      description = ''
        Orin GPU VM base configuration.
        Profiles can extend this with extendModules if customization needed.
      '';
    };

    # Disp VM base configuration for profiles to extend
    dispvmBase = lib.mkOption {
      type = lib.types.unspecified;
      readOnly = true;
      description = ''
        Orin Disp VM base configuration.
        Profiles can extend this with extendModules if customization needed.
      '';
    };

    guivmBase = lib.mkOption {
      type = lib.types.unspecified;
      readOnly = true;
      description = "Orin GUI VM base for profiles to extend (AArch64 analogue of laptop-x86.guivmBase).";
    };

    mkAppVm = lib.mkOption {
      type = lib.types.unspecified;
      readOnly = true;
      description = "Create an App VM on the Orin base (AArch64 analogue of laptop-x86.mkAppVm).";
    };
  };

  config = lib.mkIf cfg.enable {
    ghaf = {
      # Orin devices are embedded, not laptops
      hardware.definition.type = "embedded";

      # Avoid non-cross-compilable desktop features unavailable on Orin.
      global-config.features.fprint.enable = false;

      global-config.features.performance.enable = false;

      global-config.features.power-manager.enable = false;

      profiles = {
        # Export Net VM base for profiles to extend
        orin.netvmBase = lib.nixosSystem {
          modules = [
            inputs.self.nixosModules.microvm-nix
            inputs.self.nixosModules.netvm-base
            # Import nixpkgs config module to get overlays
            {
              nixpkgs = {
                hostPlatform.system = "aarch64-linux";
                inherit (config.nixpkgs) overlays;
                inherit (config.nixpkgs) config;
              };
            }
          ];
          specialArgs = lib.ghaf.vm.mkSpecialArgs {
            inherit lib inputs;
            globalConfig = hostGlobalConfig;
            hostConfig = lib.ghaf.vm.mkHostConfig {
              inherit config;
              vmName = "net-vm";
            };
            # Note: netvm.wifi now controlled via globalConfig.features.wifi
          };
        };

        # Export Admin VM base for profiles to extend
        orin.adminvmBase = lib.nixosSystem {
          modules = [
            inputs.self.nixosModules.microvm-nix
            inputs.self.nixosModules.adminvm-base
            # Import nixpkgs config module to get overlays
            {
              nixpkgs = {
                hostPlatform.system = "aarch64-linux";
                inherit (config.nixpkgs) overlays;
                inherit (config.nixpkgs) config;
              };
            }
          ];
          specialArgs = lib.ghaf.vm.mkSpecialArgs {
            inherit lib inputs;
            globalConfig = hostGlobalConfig;
            hostConfig = lib.ghaf.vm.mkHostConfig {
              inherit config;
              vmName = "admin-vm";
            };
          };
        };

        # Export GPU VM base for profiles to extend
        orin.gpuvmBase = lib.nixosSystem {
          modules = [
            inputs.self.nixosModules.microvm-nix
            inputs.self.nixosModules.gpuvm-base
            # Import nixpkgs config module to get overlays
            {
              nixpkgs = {
                hostPlatform.system = "aarch64-linux";
                inherit (config.nixpkgs) overlays;
                inherit (config.nixpkgs) config;
              };
            }
          ];
          specialArgs = lib.ghaf.vm.mkSpecialArgs {
            inherit lib inputs;
            globalConfig = hostGlobalConfig;
            hostConfig = lib.ghaf.vm.mkHostConfig {
              inherit config;
              vmName = "gpu-vm";
            };
          };
        };

        # Export Disp VM base for profiles to extend
        orin.dispvmBase = lib.nixosSystem {
          modules = [
            inputs.self.nixosModules.microvm-nix
            inputs.self.nixosModules.dispvm-base
            # Import nixpkgs config module to get overlays
            {
              nixpkgs = {
                hostPlatform.system = "aarch64-linux";
                inherit (config.nixpkgs) overlays;
                inherit (config.nixpkgs) config;
              };
            }
          ];
          specialArgs = lib.ghaf.vm.mkSpecialArgs {
            inherit lib inputs;
            globalConfig = hostGlobalConfig;
            hostConfig = lib.ghaf.vm.mkHostConfig {
              inherit config;
              vmName = "disp-vm";
            };
          };
        };

        orin.guivmBase = lib.nixosSystem {
          modules = [
            inputs.self.nixosModules.microvm-nix
            inputs.self.nixosModules.guivm-base
            inputs.self.nixosModules.guivm-features
            inputs.self.nixosModules.orin-guivm-specialization
            {
              nixpkgs = {
                hostPlatform.system = "aarch64-linux";
                inherit (config.nixpkgs) overlays;
                inherit (config.nixpkgs) config;
              };
            }
          ];
          specialArgs = lib.ghaf.vm.mkSpecialArgs {
            inherit lib inputs;
            globalConfig = hostGlobalConfig;
            hostConfig = lib.ghaf.vm.mkHostConfig {
              inherit config;
              vmName = "gui-vm";
            };
          };
        };

        orin.mkAppVm =
          vmDef:
          let
            vmCfg = config.ghaf.virtualization.vmConfig.appvms.${vmDef.name} or { };
            effectiveDef =
              vmDef
              // lib.optionalAttrs ((vmCfg.mem or null) != null) { inherit (vmCfg) mem; }
              // lib.optionalAttrs ((vmCfg.vcpu or null) != null) { inherit (vmCfg) vcpu; }
              // lib.optionalAttrs ((vmCfg.balloonRatio or null) != null) { inherit (vmCfg) balloonRatio; };
          in
          lib.nixosSystem {
            modules = [
              inputs.self.nixosModules.microvm-nix
              inputs.self.nixosModules.appvm-base
              {
                nixpkgs = {
                  hostPlatform.system = "aarch64-linux";
                  inherit (config.nixpkgs) overlays;
                  inherit (config.nixpkgs) config;
                };
              }
            ]
            ++ (vmCfg.extraModules or [ ]);
            specialArgs = lib.ghaf.vm.mkSpecialArgs {
              inherit lib inputs;
              globalConfig = hostGlobalConfig;
              hostConfig =
                lib.ghaf.vm.mkHostConfig {
                  inherit config;
                  vmName = "${effectiveDef.name}-vm";
                }
                // {
                  appvm = effectiveDef;
                  sharedVmDirectory =
                    config.ghaf.virtualization.microvm-host.sharedVmDirectory or {
                      enable = false;
                      vms = [ ];
                    };
                };
            };
          };

        graphics = {
          enable = true;
          # Explicitly enable auto-login for Orins
          autoLogin = {
            enable = true;
            user = config.ghaf.users.admin.name;
          };
          # We might be able to enable bluetooth and networkManager
          # together with applets without dbusProxy on Orins
          bluetooth.applet.enable = false;
          networkManager.applet.enable = false;
        };
      };

      # Disable suspend by default, not working as intended
      services.power-manager.suspend.enable = false;

      graphics.cosmic = {
        # Crucial for Orin devices to use the correct render device
        # Also needs 'mesa' to be in hardware.graphics.extraPackages
        renderDevice = lib.mkDefault "/dev/dri/renderD128";
        # Keep only essential applets for Orin devices
        topPanelApplets.right = [
          "com.system76.CosmicAppletInputSources"
          "com.system76.CosmicAppletStatusArea"
          "com.system76.CosmicAppletTiling"
          "com.system76.CosmicAppletPower"
        ];
        bottomPanelApplets.right = [
          "com.system76.CosmicAppletInputSources"
          "com.system76.CosmicAppletStatusArea"
          "com.system76.CosmicAppletTiling"
          "com.system76.CosmicAppletPower"
        ];
        screenRecorder.enable = false;
        idleManagement.screenOffTime = lib.mkForce 0;
        idleManagement.suspendOnBattery = lib.mkForce 0;
        idleManagement.suspendOnAC = lib.mkForce 0;
      };

      reference.programs.windows-launcher.enable = true;
      reference.host-demo-apps.demo-apps.enableDemoApplications = true;

      hardware.nvidia = {
        virtualization.enable = true;
        # MGBE0 passthrough is AGX-only, so it's enabled per-SoM in the AGX
        # modules, not in this NX-shared profile: NX has no MGBE0 and would
        # crash net-vm on `-device vfio-platform,host=6800000.ethernet`.
        passthroughs.host.uarta.enable = false;
        # uarti passthrough exits(1) in QEMU's add_fdt_node() (dynamic sysbus
        # device, no FDT binding); needs a binding like mgbe0_net_vm has.
        passthroughs.uarti_net_vm.enable = false;
      };

      # Virtualization options
      virtualization = {
        microvm-host = {
          enable = true;
          networkSupport = true;
          sharedVmDirectory = {
            enable = false;
          };
        };

        microvm = {
          netvm = {
            enable = true;
            # wifi is now controlled via ghaf.global-config.features.wifi
            # Use evaluatedConfig pattern - extend netvmBase with vmConfig modules
            evaluatedConfig = config.ghaf.profiles.orin.netvmBase.extendModules {
              modules = lib.ghaf.vm.applyVmConfig {
                inherit config;
                vmName = "netvm";
              };
            };
          };

          adminvm = {
            enable = true;
            # Use evaluatedConfig pattern - common is passed via hostConfig
            evaluatedConfig = cfg.adminvmBase.extendModules {
              modules = lib.ghaf.vm.applyVmConfig {
                inherit config;
                vmName = "adminvm";
              };
            };
          };

          # GPU VM: enable comes from the gpu-vm passthrough module
          # (ghaf.hardware.nvidia.passthroughs.gpu_vm), which sets
          # ghaf.virtualization.microvm.gpuvm.enable = true under its own mkIf.
          # Here we only provide the evaluatedConfig, extending gpuvmBase with
          # the hardware.definition.gpuvm.extraModules (DTB, vfio, guest kernel)
          # via applyVmConfig.
          gpuvm = {
            evaluatedConfig = config.ghaf.profiles.orin.gpuvmBase.extendModules {
              modules = lib.ghaf.vm.applyVmConfig {
                inherit config;
                vmName = "gpuvm";
              };
            };
          };

          # Disp VM: enable comes from the disp_vm passthrough module (sets
          # dispvm.enable under its own mkIf). Here we only provide
          # evaluatedConfig, extending dispvmBase with
          # hardware.definition.dispvm.extraModules (DTB, vfio, guest kernel).
          dispvm = {
            evaluatedConfig = config.ghaf.profiles.orin.dispvmBase.extendModules {
              modules = lib.ghaf.vm.applyVmConfig {
                inherit config;
                vmName = "dispvm";
              };
            };
          };

          idsvm = {
            enable = false;
          };

          guivm = {
            enable = lib.mkDefault false;
            # fprint/yubikey/brightness now controlled via ghaf.global-config.features
            # Profiles can override this hardware-only guest composition.
            evaluatedConfig = lib.mkDefault (
              config.ghaf.profiles.orin.guivmBase.extendModules {
                modules = lib.ghaf.vm.applyVmConfig {
                  inherit config;
                  vmName = "guivm";
                };
              }
            );
          };

          audiovm = {
            enable = false;
            # audio now controlled via ghaf.global-config.features.audio
          };
        };

        #nvidia-podman.daemon.enable = true;
        nvidia-docker.daemon.enable = true;
      };

      host.networking = {
        enable = true;
      };

      # Allow admin UI login
      users.admin.enableUILogin = true;
    };
    environment.variables.SYSTEMD_RELAX_ESP_CHECKS = "1";

    system.build.installBootLoader = lib.mkForce (
      lib.getExe (
        pkgs.writeShellApplication {
          name = "install-bootloader-wrapper";
          runtimeInputs = [
            pkgs.systemd
            pkgs.coreutils
            pkgs.util-linux
            pkgs.gawk
            pkgs.gnugrep
          ];
          text = ''
            esp="/boot"
            export SYSTEMD_RELAX_ESP_CHECKS=1

            echo "[ghaf] installing systemd-boot"
            # `install` is idempotent over an existing same-or-older loader, so
            # this fallback is for the cases it genuinely refuses: a newer
            # loader already present, ESP not found, EFI variables unwritable.
            if ! bootctl --esp-path="$esp" install; then
              echo "[ghaf] bootctl install failed, attempting update" >&2
              bootctl --esp-path="$esp" update
            fi
            ${lib.optionalString regenerateEsp ''
              # Build the new generation on the rootfs first. Generating straight
              # into the ESP would leave it unbootable if the script failed
              # halfway.
              staging=$(mktemp -d)
              trap 'rm -rf "$staging"' EXIT

              latest=0
              for link in /nix/var/nix/profiles/system-*-link; do
                if [[ ! -L "$link" ]]; then
                  continue
                fi
                n=''${link#/nix/var/nix/profiles/system-}
                n=''${n%-link}
                if [[ "$n" -gt "$latest" ]]; then
                  latest=$n
                fi
              done

              generation=$((latest + 1))
              echo "[ghaf] registering $1 as system profile generation $generation"
              ln -sfn "$1" "/nix/var/nix/profiles/system-$generation-link"
              ln -sfn "system-$generation-link" /nix/var/nix/profiles/system

              echo "[ghaf] adding generation $generation for $1"
              ${espContents} \
                --toplevel "$1" \
                --output "$staging" \
                --device-tree ${espDtbPath} \
                --generation "$generation"

              entry="$staging/loader/entries/nixos-generation-$generation.conf"
              if [[ ! -f "$entry" ]]; then
                echo "[ghaf] mk-esp-contents wrote no loader entry" >&2
                exit 1
              fi

              linux_path=$(awk '$1 == "linux" { print $2 }' "$entry")
              if [[ -z "$linux_path" || ! -f "$staging/$linux_path" ]]; then
                echo "[ghaf] loader entry names a kernel that was not staged: $linux_path" >&2
                exit 1
              fi

              entries="$esp/loader/entries"
              rm -f "$entries/nixos-generation-$generation.conf"

              collect_garbage() {
                local f
                for f in "$esp"/EFI/nixos/*; do
                  [[ -e "$f" ]] || continue
                  grep -qsF "/EFI/nixos/''${f##*/}" "$entries"/nixos-generation-*.conf || rm -f "$f"
                done
              }

              # Space required for the new generation. Don't count images shared with a previous generation
              needed_bytes() {
                local f total=0
                for f in "$staging"/EFI/nixos/*; do
                  [[ -e "$esp/EFI/nixos/''${f##*/}" ]] && continue
                  total=$((total + $(stat -c %s "$f")))
                done
                # Slack for the loader binaries and FAT cluster rounding.
                echo $((total + 4 * 1024 * 1024))
              }

              # Free space until the new generation fits (a 256 MiB ESP can fit about two generations)

              collect_garbage

              while [[ "$(needed_bytes)" -gt "$(df --output=avail -B1 "$esp" | tail -n1)" ]]; do
                oldest=""
                for e in "$entries"/nixos-generation-*.conf; do
                  [[ -e "$e" ]] || continue
                  n=''${e##*/nixos-generation-}
                  n=''${n%.conf}
                  if [[ -z "$oldest" || "$n" -lt "$oldest" ]]; then
                    oldest=$n
                  fi
                done
                if [[ -z "$oldest" ]]; then
                  echo "[ghaf] generation $generation does not fit on $esp" >&2
                  exit 1
                fi
                echo "[ghaf] removing ESP generation $oldest to make room"
                rm -f "$entries/nixos-generation-$oldest.conf"
                collect_garbage
              done

              cp -r "$staging/." "$esp/"

              if [ ! -f "$esp/$linux_path" ]; then
                echo "[ghaf] kernel missing from the ESP after copy: $linux_path" >&2
                exit 1
              fi
            ''}

            # `update` exits 0 when there is nothing installed to update, so its
            # status cannot stand in for "a loader is present". Check the
            # postcondition directly, or a failed install reports success and
            # the device reboots without a bootloader.
            shopt -s nullglob
            loaders=("$esp"/EFI/systemd/systemd-boot*.efi)
            shopt -u nullglob
            if [ ''${#loaders[@]} -eq 0 ]; then
              echo "[ghaf] no systemd-boot binary in the ESP after install/update" >&2
              exit 1
            fi
          '';
        }
      )
    );

    # Cosmic on orin
    environment.sessionVariables = {
      GBM_BACKEND = "dri";
      __EGL_VENDOR_LIBRARY_FILENAMES = "/run/opengl-driver/share/glvnd/egl_vendor.d/50_mesa.json";
    };

    systemd.services.ghaf-ensure-system-profile = {
      description = "Ensure persistent NixOS system profile exists";
      wantedBy = [ "multi-user.target" ];
      after = [ "local-fs.target" ];
      before = [ "nix-gc.service" ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${ensureSystemProfile}/bin/ghaf-ensure-system-profile";
      };
    };

    # Cosmic on orin
    hardware.graphics.extraPackages = lib.mkAfter [
      pkgs.mesa
    ];

    # Cosmic on orin
    users.users.ghaf.extraGroups = [ "video" ];

  };
}
