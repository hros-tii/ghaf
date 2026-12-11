# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# g2g-llm: the GPU VM's LLM for app VMs over g2g, without HTTP.
#   out:    bin/g2g-llm-worker    one per client VM: llama.cpp (libllama +
#                                 libmtmd) with CUDA, its own GPU context
#   client: bin/g2g-llm-ask       for app VMs; asks the VM's g2gd for the
#                                 service "llm", so it links nothing but libc
# g2gd and the router that hands each VM's sessions to its worker are in
# Rust: ../g2g-rs (g2gd, g2g-llm-router). The router speaks wire.h with the
# workers.
# llama.cpp's headers come from its source, the same version as its libraries.
# Its GPU backend (libggml-cuda.so) is loaded at run time from its bin/.
{
  stdenv,
  llama-cpp-cuda,
}:
stdenv.mkDerivation {
  pname = "g2g-llm";
  version = "0.3";
  src = ./.;
  outputs = [
    "out"
    "client"
  ];
  buildInputs = [ llama-cpp-cuda ];
  dontConfigure = true;
  buildPhase = ''
    runHook preBuild
    S=${llama-cpp-cuda.src}
    CFLAGS="-O2 -Wall -Wextra"
    $CC $CFLAGS -I$S/include -I$S/ggml/include -I$S/tools/mtmd \
      -DG2G_GGML_BACKEND_DIR='"${llama-cpp-cuda}/bin"' \
      -o g2g-llm-worker worker.c engine.c \
      -L${llama-cpp-cuda}/lib -lmtmd -lllama -lggml -lggml-base
    $CC $CFLAGS -I${../g2g-rs/include} -o g2g-llm-ask ask.c
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    install -Dm755 g2g-llm-worker $out/bin/g2g-llm-worker
    install -Dm755 g2g-llm-ask $client/bin/g2g-llm-ask
    runHook postInstall
  '';
}
