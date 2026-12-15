# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# Boot a VM through pKVM's pvmfw with verified boot. `name` is its
# com.android.virt.name, from which pvmfw derives its g2g identity. pvmfw expects one vbmeta, as an
# AVB footer on the kernel (partition "boot"), carrying the initrd's hash. The
# initrd is described as "initrd_debug" so the VM stays debuggable and pvmfw
# passes the NixOS command line (init=...) through unfiltered.
#
# One kernel Image for all VMs: the footer is the only part of the signed
# kernel that differs between VMs (the initrd's hash and the VM's name), and
# avbtool only appends it. So the image carries the Image once and a few KB of
# footer ("tail") per VM, and the host puts the two together before the VM
# starts. The host is not trusted with this: pvmfw, inside the protected VM,
# checks the signature and the hashes of the kernel and the initrd, so a wrong
# or tampered kernel just does not boot.
#
# TEST ONLY: testkey_rsa4096.pem is AOSP's public AVB test key, the one
# pvmfw-standalone embeds by default. Anyone can sign with it.
name:
{ config, pkgs, ... }:
let
  key = ./avb/testkey_rsa4096.pem;
  # Fixed salt so the signed kernel is reproducible.
  salt = builtins.hashString "sha256" "ghaf-${name}-avb";

  # The kernel Image alone. Its name and inputs do not depend on the VM, so VMs
  # with the same kernel share this one store path.
  kernelImage = pkgs.runCommand "pvm-kernel-image" { } ''
    install -D -m 0644 ${config.boot.kernelPackages.kernel.out}/Image $out/Image
  '';

  # This VM's AVB footer: what avbtool appends to the Image when it signs it.
  avbTail =
    pkgs.runCommand "${name}-kernel-avb-tail"
      {
        # avbtool comes with android-tools; it signs through the openssl CLI.
        nativeBuildInputs = [
          pkgs.buildPackages.android-tools
          pkgs.buildPackages.openssl
        ];
      }
      ''
        install -m 0644 ${kernelImage}/Image signed
        install -m 0644 ${config.microvm.initrdPath} initrd

        # The initrd's hash descriptor; the initrd itself is not modified.
        avbtool add_hash_footer \
          --image initrd --partition_name initrd_debug --dynamic_partition_size \
          --do_not_append_vbmeta_image --output_vbmeta_image initrd_debug.vbmeta \
          --salt ${salt}

        # The kernel's footer: its own hash plus the initrd's, signed.
        avbtool add_hash_footer \
          --image signed --partition_name boot --dynamic_partition_size \
          --algorithm SHA256_RSA4096 --key ${key} \
          --prop com.android.virt.name:${name} \
          --include_descriptors_from_image initrd_debug.vbmeta \
          --salt ${salt}
        avbtool info_image --image signed

        # Keep only what follows the Image, and make sure that the Image plus
        # this tail is exactly the signed kernel.
        mkdir -p $out
        size=$(stat -c %s ${kernelImage}/Image)
        tail -c +$((size + 1)) signed > $out/tail
        cat ${kernelImage}/Image $out/tail | cmp - signed
        echo "kernel Image: $size bytes, ${name}'s footer: $(stat -c %s $out/tail) bytes"
      '';

  # Where the host puts the two together, next to pvmfw's other per-VM state
  # (pvmfw-instances.nix). On disk, not in /run, so it costs no RAM.
  assembled = "/persist/pvmfw/${name}/kernel.img";

  # The g2g whitelist. It rides in the initrd, which the AVB footer covers;
  # the rootfs is not authenticated. The g2g tools themselves (g2gd, ...)
  # come from the g2g-tools flake input.
  g2gPeers = pkgs.writeText "g2g-peers" ''
    # The VMs this one exchanges guest-to-guest messages with.
    admin-vm
    net-vm
    gui-vm
  '';
in
{
  ghaf.virtualization.microvm.protected-vm.pkvmFirmware = true;
  # The runner hands crosvm $kernel/Image: here, the kernel the host assembles.
  microvm.kernel = pkgs.runCommand "${name}-kernel-avb" { } ''
    mkdir -p $out
    ln -s ${assembled} $out/Image
  '';
  # On the host, as the microvm user, just before crosvm starts. Rewritten only
  # when it differs, so the flash is not written at every start. The store
  # paths are in the runner, so a new kernel or footer is a new runner, and
  # pvmfw-instances.nix starts a fresh instance.img for it.
  microvm.preStart = ''
    k=${assembled}
    if ! ${pkgs.coreutils}/bin/cat ${kernelImage}/Image ${avbTail}/tail | ${pkgs.diffutils}/bin/cmp -s - "$k"; then
      ${pkgs.coreutils}/bin/cat ${kernelImage}/Image ${avbTail}/tail > "$k.tmp" || exit 1
      ${pkgs.coreutils}/bin/mv -f "$k.tmp" "$k" || exit 1
    fi
  '';
  # pvmfw's per-VM state, made on the host by pvmfw-instances.nix.
  microvm.crosvm.extraArgs = [
    "--block"
    "/persist/pvmfw/${name}/instance.img,o_direct=false,ro=false"
    "--device-tree-overlay"
    "/persist/pvmfw/${name}/instance_id.dtbo"
  ];
  # Stage 1 copies the peers out of the signed initrd into /run, which
  # systemd keeps across switch-root.
  boot.initrd.systemd.storePaths = [
    g2gPeers
    "${pkgs.coreutils}/bin/install"
  ];
  boot.initrd.systemd.services.g2g-stage = {
    description = "Copy the g2g peers out of the signed initrd";
    wantedBy = [ "initrd.target" ];
    before = [ "initrd-switch-root.target" ];
    unitConfig.DefaultDependencies = false;
    serviceConfig = {
      Type = "oneshot";
      ExecStart = "${pkgs.coreutils}/bin/install -D -m 0400 ${g2gPeers} /run/g2g/peers";
    };
  };

}
