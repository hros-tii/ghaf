# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# g2g in Rust: a port of libg2g (wire-compatible with the C one) and the
# services built on it.
#   bin/g2g-broker        a VM's one g2g process, for its apps (g2g-broker.nix);
#                         apps use include/g2g-broker.h, no library
#   bin/g2g-llm-listener  the GPU VM's g2g side of g2g-llm (see g2g-llm.nix)
# Only dependency: the libc crate. The unit tests (SHA-256 vectors, DICE CBOR,
# rings against a hostile peer, the SIGBUS guard) run when not cross-compiling.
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
