# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# g2g in Rust: a port of libg2g (wire-compatible with the C one) and the
# services built on it.
#   bin/g2gd            a VM's one g2g process: its apps reach other VMs'
#                       services through it, and other VMs reach this VM's
#                       (g2gd.nix). Apps use include/g2gd.h, no library.
#   bin/g2g-llm-router  the GPU VM's "llm" service: hands each VM's sessions
#                       to that VM's worker (g2g-llm.nix). No g2g access.
# Dependencies: the libc and sha2 crates. The unit tests (identities, DICE
# CBOR, rings against a hostile peer, the SIGBUS guard, socket framing) run
# when not cross-compiling.
{
  lib,
  stdenv,
  rustPlatform,
}:
rustPlatform.buildRustPackage {
  pname = "g2g-rs";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  doCheck = stdenv.buildPlatform.canExecute stdenv.hostPlatform;
  meta = {
    description = "Guest-to-guest channels between protected pKVM VMs (Rust)";
    license = lib.licenses.asl20;
  };
}
