# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# g2g-llm: the GPU VM's LLM for app VMs over libg2g, without HTTP.
#   out:    bin/g2g-llm-listener  owns /dev/pkvm-g2g, passes each client VM's
#                                 sessions to that VM's worker; no llama.cpp,
#                                 no CUDA
#           bin/g2g-llm-worker    one per client VM: llama.cpp (libllama +
#                                 libmtmd) with CUDA, its own GPU context
#   client: bin/g2g-llm-ask       for app VMs; needs nothing from llama.cpp, so
#                                 its closure has no CUDA libraries
# llama.cpp's headers come from its source, the same version as its libraries.
# Its GPU backend (libggml-cuda.so) is loaded at run time from its bin/.
{
  stdenv,
  openssl,
  llama-cpp-cuda,
}:
stdenv.mkDerivation {
  pname = "g2g-llm";
  version = "0.2";
  src = ./.;
  outputs = [
    "out"
    "client"
  ];
  buildInputs = [
    openssl
    llama-cpp-cuda
  ];
  dontConfigure = true;
  buildPhase = ''
    runHook preBuild
    L=${../libg2g}
    S=${llama-cpp-cuda.src}
    CFLAGS="-O2 -Wall -Wextra -I$L"
    $CC $CFLAGS -fvisibility=hidden -c $L/g2g.c -o g2g.o
    $CC $CFLAGS -o g2g-llm-listener listener.c g2g.o -lcrypto
    $CC $CFLAGS -I$S/include -I$S/ggml/include -I$S/tools/mtmd \
      -DG2G_GGML_BACKEND_DIR='"${llama-cpp-cuda}/bin"' \
      -o g2g-llm-worker worker.c engine.c \
      -L${llama-cpp-cuda}/lib -lmtmd -lllama -lggml -lggml-base
    $CC $CFLAGS -o g2g-llm-ask ask.c g2g.o -lcrypto
    runHook postBuild
  '';
  installPhase = ''
    runHook preInstall
    install -Dm755 g2g-llm-listener $out/bin/g2g-llm-listener
    install -Dm755 g2g-llm-worker $out/bin/g2g-llm-worker
    install -Dm755 g2g-llm-ask $client/bin/g2g-llm-ask
    runHook postInstall
  '';
}
