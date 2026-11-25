# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# Stable Linux 6.18 kernel with pKVM patches for arm64.
# The same kernel is used for both host and guests on pvm target, only with different defconfigs.
#
{
  nvidia-jetpack7,
  fetchFromGitHub,
  ccacheStdenv,
  structuredExtraConfig ? { },
  argsOverride ? { },
  ...
}@args:
nvidia-jetpack7.kernel.override {
  inherit structuredExtraConfig;

  argsOverride =
    args
    // {
      pname = "linux-pkvm-jetson";
      version = "6.18.63";
      extraMeta.branch = "pkvm-stable-dev";

      src = fetchFromGitHub {
        owner = "tiiuae";
        repo = "linux-pkvm-jetson";
        rev = "e525c57af4a8dc4510c75b7af970197bf6bebcfa"; # pkvm-stable-dev - 1-12-2026
        hash = "sha256-06lQSDnHcB7lXRm7g2w0hJ4RAaGqy2VL29ya1IvmjLk=";
      };

      # If kernelPatches is passed as a named argument, it causes an error when the caller doesn't
      # provide a value. The argument will get a default value from nixpkgs (thanks to callPackage),
      # which has an invalid type for the buildLinux derivation (set instead of list).
      #   (see https://github.com/NixOS/nixpkgs/blob/2786a2a72088ecf32aea5b3ec52099e6a7cff78f/pkgs/top-level/linux-kernels.nix#L31
      #   for the initial definition)
      # Instead we pass the argument through 'args', which doesn't inherit the nixpkgs expression.
      kernelPatches = (args.kernelPatches or [ ]) ++ [
        {
          name = "pkvm guest: MMIO-guard-map earlycon";
          patch = ./pkvm-guest-mmio-guard-earlycon.patch;
        }
      ];

      stdenv = ccacheStdenv;
    }
    // argsOverride;
}
