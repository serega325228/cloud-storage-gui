# GUI plan: owner names, search, folder transfers and persistent sign-in

Companion: [backend plan](../cloud-storage/TRANSFER_AND_SESSION_PLAN.md). Keep the existing Slint controls, Rust worker and [native QA rules](.omp/RULES.md). This plan distinguishes observed code paths from deployment causes that still need verification.

## 1. Diagnose the server mismatch and restore search

`src/api/scope.rs` sends `POST /v2/search`; `src/api.rs` sends `POST /v2/chat`. Both use `research_error`. A 404 whose message is not exactly `not found`, any 405 or any 501 becomes the reported upgrade message. This does **not** establish that the server is old. `src/drive/scope.rs::search_page` can also reinterpret a retained 404/403 as a lost location. Meanwhile `GET /nodes` on the checked-out server already includes owner and folder metadata.

1. Start with the [direct API versus configured URL comparison](../cloud-storage/TRANSFER_AND_SESSION_PLAN.md). Check the Server URL, `CLOUD_STORAGE_URL`, platform default, port and path prefix. `Client::request` appends segments to the base; entering a base ending in `/v2` can duplicate that segment. Do not guess a new host, strip arbitrary prefixes or send credentials to a public download origin.
2. Keep **Test connection** honest: `/health` confirms reachability only. After sign-in, read authenticated `GET /capabilities` once per connection for `search_v2`, `chat_v2`, `node_metadata` and `ai_enabled`. Missing or blocked capability data means unknown; still try the actual operation. Clear it on account/server change. Show safe diagnostic details such as `POST /v2/search · HTTP 405`, never raw bodies, query text, filenames, tokens or full URLs.
3. In `src/api/transport.rs`, `src/api/scope.rs` and `src/drive/scope.rs`, preserve the HTTP status and existing `HttpFailure.code`. Map errors once, without reclassifying them by translated strings. Prefer the backend codes below; recognize legacy structured responses conservatively.

| Response | User action |
| --- | --- |
| 404 `scope_unavailable` or a confirmed inaccessible selection | Clear stale results and review the file or chosen locations. Never broaden the search. |
| `route_not_found`, bare/HTML 404, 405 or 501 | Identify the failing operation and advise checking the private API address, proxy mapping and server version. Only claim unsupported when confirmed. |
| 409 `search_restart` on continuation | Drop the cursor and offer to restart with the same scope and file limit. |
| 503 `ai_disabled` / 502 `provider_unavailable` | Distinguish disabled AI from an unavailable provider. Neither means the route is missing. |
| Network failure, authentication failure or malformed success | Preserve the corresponding connection, sign-in or invalid-response error. Do not suggest an upgrade by default. |

4. Keep 1–20 distinct files, grouped citations, search pagination, chat history and the current scope. Do not silently retry legacy `/search` or `/chat`: they cap passages instead of files. Do not automatically replay a chat request after an ambiguous failure.

**Verify:** exercise both operations against the same deployed API with a known indexed phrase, through a prefix and without one. Check global, single-file, marked, empty and revoked searches, continuation, AI disabled, bare proxy errors and an older server without capabilities. Confirm the search result and chat source open the correct file. Update the old upgrade-message assertions in `src/api/scope.rs`.

## 2. Show the real owner, including “you”

`src/presentation.rs::entry` already compares IDs, but `ui/panels.slint::FileActions` hides the owner line for owned items. Shared entries and `src/drive/scope.rs::location` independently fall back to **Owner unavailable** when `owner_username` is absent.

- Use one Rust owner formatter for Details and the location picker. If `owner_id` equals the authenticated `user_id`, show **Owner: you** even if the username field is absent. Otherwise show **Owner: username** from the server. Keep **Read only** separate and only for shared items. Do not compare display strings in Slint or infer ownership from a name.
- Use full list/detail reads, not create/edit receipts, when constructing display models. If a shared item's list metadata is incomplete, refresh its details when opened, not once per list row. When a current server still omits the username, show one actionable metadata/connection warning and offer Refresh. Never substitute a UUID, another user's cached name or a fabricated owner. Keep duplicate-name item disambiguation separate.
- Test own and shared files/folders, inherited shares, a recipient-owned copy, missing/empty metadata, a username matching the viewer's display name but a different ID, revoked access, account changes and restored sessions. Update `src/presentation.rs` and `src/drive/scope.rs` expectations. Verify the actual owner line in the panel, not just the Rust model.

## 3. Count and display folder sizes

`src/api.rs::Node` already decodes `folder_size_bytes`; `src/presentation.rs` uses it for folders and `size` for files. `ui/files.slint` and `ui/panels.slint` already have size slots. Determine whether the field is missing on the wire, stale in the model or clipped before changing the layout.

- Show the recursive total of completed files in compact rows, the wide Size column and Details. Use the existing byte formatter. A returned zero is **0 B**. Missing metadata is unknown, not zero. Keep the transfer size of a folder null. Do not enumerate a remote tree on the GUI thread to recalculate totals.
- Refresh the visible listing and affected open Details after folder upload, resume, cancellation with partial success, move, copy and deletion. Re-read parent totals when navigating back. Ignore late replies from a previous folder or account. Keep manual refresh for changes made elsewhere.
- Verify 3 direct bytes plus 7 nested bytes shows **10 B** while a third upload is unfinished. Complete, move and delete that file and compare the displayed total with the authenticated response. Cover empty and shared folders, large totals above 4 GiB, old endpoints and narrow windows.

## 4. Drag from the app to Windows File Explorer

`src/native_drop.rs` handles **incoming** Winit file events. `src/selection.rs::payload` puts a process-local `Drag` into Slint user data. Explorer cannot resolve that ID to a file. Implement a native drag **source**, not another listener or a Save dialog.

1. In `ui/files.slint`, `ui/state.slint` and `src/selection.rs`, provide a discoverable desktop drag start on the file/folder icon, including shared readable items. Exclude that area from the sweep overlay. Keep the existing grip for internal cloud moves and the row body for sweep selection, preview and right-click. Dragging a marked item exports the marked set; otherwise export just that row. Snapshot IDs, account, revision and names. Reject incomplete items visibly. Do not start both drag loops or accept our own export as an upload.
2. Add a Windows-only Rust module and target-specific bindings in `Cargo.toml`. Use OLE `DoDragDrop` with `IDropSource` and `IDataObject` on an initialized STA. For remote files provide Unicode `FileGroupDescriptorW` and indexed `FileContents` streams (`IStream`) via the [Windows Shell file formats](https://learn.microsoft.com/en-us/windows/win32/shell/clipboard). Start the real drag while the mouse is held; fetch bytes on demand, not on row hover. Honor Explorer's repeated reads, seeks and cancellation with bounded buffering or a private spool.
3. For folder or mixed selections, preserve actual directories and empty folders. Provide a staged `CF_HDROP` tree with real, fully downloaded paths, not cloud IDs or a ZIP. Use delayed rendering and [asynchronous Shell extraction](https://learn.microsoft.com/en-us/windows/win32/shell/datascenarios) so large drops do not require holding the mouse through the download. Keep staging alive until the target is finished, not just until `DoDragDrop` returns. Restrict access to the OS user, check free space, clean up on completion/cancel and reclaim abandoned staging safely on restart.
4. Route authenticated reads through the existing worker in `src/lib.rs` and reuse `src/api/transfer.rs` range/length validation. Never pass an access token, refresh token, public link or local credential to Explorer. Do not block the Slint event loop on network I/O or create a second refresh owner. Report progress, access loss, insufficient space, short reads and interrupted transfers. Keep Download as a separate keyboard-accessible action.
5. **Copy by default.** Dragging out downloads a local copy. For a true move, offer a separate **Remove cloud original** confirmation for owned items after successful extraction and user verification of the local result. Never delete on mouse release, a reported drop effect alone, cancellation, a skipped/conflicting file or uncertain completion. Shared items are copy-only. Recheck ownership and the exported snapshot before removal; never delete unrelated or newly added descendants.

**Windows acceptance:** drag one file, multiple files, a shared file, an empty directory and a nested tree into actual Explorer. Compare the names, tree and bytes, including zero-length, Unicode and large files. Test Escape, conflict/skip, destination disk full, access revoked midway, interrupted network, app exit and re-entry over the app. Verify default copies preserve originals and that explicit removal cannot run on failure. A synthetic Slint drop or cross-compile is not proof of Explorer delivery.

## 5. Support folder drops in both directions

**Explorer → cloud.** `src/transfer.rs::readable_file` currently rejects directories and `src/drive/uploads.rs::Uploads` has a single parent for a flat queue. Keep the regular-file check. Change the batch model instead.

- In `Request::DropFiles` handling, classify roots before opening files. Walk directories on the worker without following symlinks, junctions or other reparse points. Record parent relationships, relative names, empty directories, byte totals and validated files. Deduplicate overlapping top-level selections without merging unrelated same-named entries. Bound traversal, support cancellation, recheck source identity and report inaccessible/unsupported entries. Never expose absolute paths in HTTP or notices.
- Extend review in `ui/panels.slint` to show the captured destination, folder/file counts, total bytes, rejected items and existing opt-in indexing for eligible files. No writes before confirmation. Allow folder-only batches, including an empty directory. Keep Shared with me read-only.
- Create folders parent-first with `Client::folder`, map each relative directory to its returned node ID and upload each file to the correct parent. Reuse checksum, progress and resume handling. Preserve created IDs across pauses. On a name conflict, skip and report that subtree rather than silently merging or overwriting. Reconcile uncertain creates before retry. Report completed, failed and unattempted entries; refresh sizes even after partial completion. Leave local originals untouched.

**Cloud → Explorer.** Enumerate authorized descendants using `GET /nodes?parent_id=…`, preserving each root and empty folder. Deduplicate overlapping roots. Validate every Windows path component, reserved names, separators, traversal, case collisions and path limits before writing under staging. Stop on lost access or changed membership rather than silently producing a different tree. Use the native export in section 4.

**Within the app.** Verify `FolderTarget`, `Ui.handle-drop` and `src/drive/destination.rs` route an owned folder to another folder, parent or root exactly once. Keep the process-local revision check; reject self, descendants, stale IDs and read-only destinations. A cloud move must not enter the upload queue.

**Verify:** replace the directory-rejection expectation in `src/transfer.rs::drop_tests` with mixed-tree and empty-folder coverage. Test nested duplicate basenames, overlapping selections, symlink loops, Windows junctions, unreadable items, conflicts, pause/resume and partial failure. Check incoming drops in Explorer and Linux X11/XWayland, plus round-trip structure and internal moves separately.

## 6. Keep the refresh token in system secure storage

`src/api/transport.rs` currently stores `Session` only in memory. The worker in `src/lib.rs` serializes refreshes. Preserve that ownership: a spent refresh token replay revokes the entire device session.

- Add **Stay signed in on this device** to `ui/login.slint` for login and registration, with a way to forget the saved account. Use a Rust credential-store abstraction with real platform backends: Windows Credential Manager (per-user, non-roaming generic credential), macOS/iOS Keychain, Linux Secret Service and Android Keystore-backed encryption of an app-private blob. Prefer maintained platform bindings. If unavailable, explain session-only mode; never fall back to plaintext files, environment variables or logs.
- Persist only the refresh token and minimum binding data: validated canonical server base including scheme, host, port and path prefix, `user_id` and `session_id`. Keep passwords and access tokens out of persistent storage and Slint models. A nonsecret last-account selector may identify the vault entry. Never send a saved credential to a changed base, redirect or different account. Require HTTPS for remote persistence; handle an explicitly trusted loopback development server separately.
- On startup restore on the worker, not the UI thread. Acquire exclusive ownership of the saved session across processes. Read the bound record and use `POST /auth/refresh` without a password. Validate the returned account, session and replacement token. Reuse the normal signed-in initialization and listing path. Do not display cached private data before authentication.
- Use the **same rotation routine** for startup, access expiry and 401 renewal. Before sending, durably mark the saved record as in-flight or consume it under the lock. Never let a crash or competing process replay a possibly spent token. Save the replacement securely before allowing another persisted refresh. A pre-send offline failure can keep an untouched record; after an ambiguous send, require sign-in. If vault replacement fails, invalidate the old record and warn that the current session cannot be restored.
- Clear or invalidate the saved record on logout even if server logout fails, confirmed revocation, expiry, identity mismatch or opt-out. Prevent logout from repersisting a token during renewal. Keep ordinary app closure distinct from logout. A locked store must not be mistaken for an invalid credential. Never print tokens in diagnostics, tests or screenshots.

**Verify:** login → close → reopen → rotate → reopen again, actual Windows Credential Manager presence without displaying the value, logout while offline, revoked/expired session, server or account switch, two app instances, locked/missing vault, crash during rotation, lost response and failed secure write. Test platform stores on their own OS; verify no password, access token or refresh token is saved in normal settings.

## Delivery checks

Resolve API parity first; then fix owner rendering, size refresh and error classification. Implement folder-aware transfers and the native Explorer source with secure session rotation shared by all requests. Run focused Rust tests and the Windows build from [.omp/RULES.md](.omp/RULES.md). Inspect Slint MCP screens at compact and desktop widths. Record real Explorer, OS vault and mobile-device outcomes separately; leave unperformed checks marked unverified.
