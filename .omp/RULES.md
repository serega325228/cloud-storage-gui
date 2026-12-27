# GUI development

For every UI task:
- Load the slint and frontend-design skills.
- Build native Slint UI, not HTML/CSS. Adapt web design principles to native applications.
- Reuse existing components and design tokens.
- Keep business logic in Rust.
- Prefer responsive layouts over absolute positioning.
- Maintain clear visual hierarchy, consistent spacing and typography.
- Avoid generic AI aesthetics, unnecessary gradients, cards, badges and decorative text.
- Verify rendering through Slint MCP screenshots.
- Test resizing and interactive states.
- Fix visual defects before marking the task complete.
- Do not claim visual verification if MCP is unavailable.
- Prefer existing Material components over custom widgets.
- Library sources: libs/material-1.1.0/
 - Documentation: https://material.slint.dev/
 - Import components from "@material".
 - Inspect their API before use.

## Build and native QA
- Run `cargo fmt --all --check` and the affected `cargo test --locked --lib` filters. For Windows from WSL, install the `x86_64-pc-windows-gnu` Rust target and `gcc-mingw-w64-x86-64-win32`, then run `cargo build-win --locked --release`.
- Use disposable accounts on the [matching backend](../../cloud-storage/README.md#client-contracts). Run `SLINT_EMIT_DEBUG_INFO=1 SLINT_MCP_PORT=8080 SLINT_LIVE_PREVIEW=1 cargo run --features slint/mcp,slint/live-preview`. Check MCP screenshots before and after interaction at 320×568, 390×844 and 1100×740. Resize during selection, preview and modal operations. Check keyboard focus, scrolling, loading, errors, empty states and long names.
- For difficult GUI tests, ask the user to test manually instead of spending time and tokens building automation or troubleshooting the test environment. Give short steps and expected results. Keep running focused tests and routine Slint MCP checks yourself. Report manual checks as unverified until the user confirms.
- In particular, ask the user to check real Explorer and Linux file-manager drops separately from internal moves. Winit 0.30 needs X11 or XWayland for Linux file drops. Ask for device checks of touch selection, Back, clipboard and native sharing; a narrow desktop window is not a phone test. Never include link secrets in screenshots.
