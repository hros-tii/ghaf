# SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
# SPDX-License-Identifier: Apache-2.0
#
# llama.cpp (llama-server, llama-mtmd-cli, ...) with CUDA for the Jetson Orin
# GPU, compute capability 8.7 only.
{ prev }:
let
  inherit (prev.nvidia-jetpack) cudaPackages;
  isCudaArchs = f: prev.lib.hasPrefix "-DCMAKE_CUDA_ARCHITECTURES" f;
in
(prev.llama-cpp.override {
  cudaSupport = true;
  inherit cudaPackages;
}).overrideAttrs
  (
    prevAttrs:
    {
      # The CUDA package set's default list is the CUDA 13 desktop one, which
      # lacks 8.7, so the Orin GPU would be skipped.
      cmakeFlags = builtins.filter (f: !isCudaArchs f) (prevAttrs.cmakeFlags or [ ]) ++ [
        "-DCMAKE_CUDA_ARCHITECTURES=87"
      ];
      meta = prevAttrs.meta // {
        broken = false;
      };
    }
    // prev.lib.optionalAttrs (prev.stdenv.buildPlatform != prev.stdenv.hostPlatform) {
      # nvcc comes from buildPackages so its setup hook exports CUDAHOSTCXX
      # from the build platform c++, which cannot find the host platform's CUDA
      # headers (cuda_runtime.h). Same as ollama-cuda.
      CUDAHOSTCXX =
        let
          inherit (cudaPackages.backendStdenv) cc;
        in
        "${cc}/bin/${cc.targetPrefix}c++";
    }
  )
