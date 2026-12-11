// SPDX-FileCopyrightText: 2022-2026 TII (SSRC) and the Ghaf contributors
// SPDX-License-Identifier: Apache-2.0

fn main() {
    let args: Vec<String> = std::env::args().collect();
    std::process::exit(g2g::llm_router::run(&args));
}
