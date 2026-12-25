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
