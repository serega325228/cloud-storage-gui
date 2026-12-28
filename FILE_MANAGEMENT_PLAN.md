# GUI plan: desktop file management and search limits

Companion: [backend plan](../cloud-storage/FILE_MANAGEMENT_PLAN.md). Keep native Slint, existing Material controls and Rust-owned state per [.omp/RULES.md](.omp/RULES.md). Preserve touch and keyboard access while changing desktop mouse behavior.

## 1. Always show a 1–20 file limit

`ui/research.slint` currently offers **No limit** and **Set limit**. The enabled mode already sends a distinct-file cap. Keep that mode only, with **Maximum files: − 5 +** in Content search and File chat. Disable minus at 1 and plus at 20. Keep **All indexed files** as a location choice, not a way to remove the cap.

- Remove `limit-enabled` from `ui/state.slint` and the enabled argument from both submission paths. Keep one numeric value, **default 5**, reset on sign-out. Update `src/lib.rs` submission, reset and error wording, `src/drive/scope.rs` page state, `src/api.rs` and `src/api/scope.rs`. Replace optional limits with a validated value. Validate before narrowing to `u8`.
- Always send integer `source_limit` to `/v2/search` and `/v2/chat`, including cursor requests. Changing it invalidates search results and cursors together; do not rewrite previous chat turns. Keep existing file-ID grouping, passage numbers, **Load more**, context warnings and scope selection. A cap of 2 allows many passages from at most two files across all pages.
- **Verify:** first launch, sign-out, Enter and button submission, values 1/5/20, invalid 0/21, global/file/marked searches, chat and continuation after changing the value. Check one file with >20 passages, two files with the same name and a scope with fewer files than requested. Replace tests expecting omitted limits.

## 2. Remove lagging button tooltips

Choose removal rather than adjusting delays or stacking. Material's `extended_touch_area.slint` and `state_layer.slint` create local hover children; `icon_button.slint` and `filled_icon_button.slint` also derive accessible names from the tooltip. Removing only the string would leave unnamed controls.

- Replace app-provided `tooltip` bindings with explicit `accessible-label` values, including dynamic labels. Cover `ui/files.slint` (Clear selection, Refresh and compact actions), `ui/research.slint`, `ui/panels.slint`, `ui/common.slint`, `ui/scope.slint`, `ui/copies.slint`, `ui/links.slint`, `ui/app.slint`, `ui/login.slint` and `ui/account.slint`. Check trailing clear icons too. Keep visible action text, keyboard focus, pressed/hover feedback and useful error notices. Do not patch the vendored library or globally disable pointer feedback.
- **Verify:** rapidly hover the cross, neighboring actions and controls near panel edges. Scroll, resize, open/close a panel and move away while hovering. No delayed text, clipped bubbles or stale labels behind other blocks. Inspect accessible names and keyboard activation on icon-only controls.

## 3. Double-left preview and right-click Details

`ui/files.slint::FileList` places a desktop sweep `TouchArea` over the rows. It currently calls `row-pressed` on release; `src/selection.rs` can open Details immediately. Changing only the underlying `FileRow` click handler will miss desktop events.

| Desktop gesture on a row body | Result |
| --- | --- |
| Single left click on a file | Select it immediately, without opening a panel or downloading content. |
| Double left click on the same file | Open Preview once, without flashing Details. For incomplete or unsupported files, open Details with the reason instead. |
| Single right click on a file or folder | Open that item's existing Details and actions panel once, without entering a folder or starting a drag. |
| Left click on a folder | Preserve current folder navigation outside selection mode. |
| Left drag / move grip | Preserve range selection / internal cloud move respectively. |

- Handle button-aware press/release and native double-click recognition in the desktop hit layer. Resolve the visible row using the current scroll offset and `row-at`; track the stable ID across clicks. Do not interpret clicks on two different rows as a double-click. Keep plain selection distinct from Ctrl/Cmd toggles and Shift ranges. Suppress activation after a sweep, cancellation, refresh/reorder or modifier gesture. Keep checkboxes, ellipsis, move grip, scrollbars, keyboard activation and mobile tap/hold independent.
- Add a direct preview-by-ID request through `ui/state.slint`, `src/lib.rs` and `src/drive.rs`. Refresh node metadata, reuse `can_preview`, `src/api/transfer.rs` and the bounded read-only text preview. `src/drive/text.rs` currently requires `Panel::Info` and the selected ID before showing results. Support the list origin explicitly; retain stale-response protection and set the correct selected node for Download. Never preview the previously selected file. Return to the same list, filter and scroll position on dismissal.
- **Verify:** owned and shared files, Unicode, empty/truncated text, unsupported binary, incomplete upload, access revoked between clicks, right-click on a nonselected row, fast clicks across rows, filtered/scrolled lists, drag then release, and cancel. Check exactly one preview request and no accidental move or save.

## 4. Upload files dropped from the desktop file explorer

Current `FolderTarget` and `src/selection.rs` accept process-local drag data for cloud moves. Add a separate native **upload** path, not a path textbox or another file picker. A drop copies bytes to cloud storage; **never delete or move the local original**.

1. In `ui/files.slint`, accept native file drops over the current My files list, including empty space and the empty-folder view. Over an owned folder, highlight that folder as the destination; otherwise show the current folder. Only one target may accept a drop. Reject Shared with me, inactive sessions, busy/modal states and unsupported payloads. Keep private move payloads on their existing revision-checked route.
2. Use Slint 1.19.1 [`DataTransfer`](https://docs.rs/slint/1.19.1/slint/struct.DataTransfer.html): check `has_file_paths()` during hover, advertise **copy** rather than move, then resolve `file_paths()` once on drop and handle read errors. The transfer object is not `Send`; pass owned `PathBuf` values and a captured destination ID to the worker, not the event. Never interpret arbitrary text, URLs or foreign IDs as paths. Prove native delivery with Windows Explorer and a Linux file manager on the actual desktop backends, not only synthetic events.
3. Extract reusable path validation from `src/transfer.rs::Source::pick`. On the worker validate readable regular files, supported basenames and sizes. Report directories, special files, broken links, duplicate paths and unreadable entries explicitly. Do not recursively upload a dropped directory or silently follow links. Recheck the target and source before transfer. Send only the basename, never an absolute local path, to the API.
4. Extend `src/drive.rs` and `ui/panels.slint` from a single pending source to a batch review showing destination, file count, sizes, rejected items and explicit indexing choice for eligible files. Cancel before confirmation creates nothing. Reuse the normal upload, checksum, pause/resume and conflict handling sequentially on the authenticated worker. Do not overwrite or automatically replay an ambiguous creation. Report completed, failed and unattempted items, retain resumable uploads and refresh the affected listing and search state. Clear pending paths on session change.
5. **Verify:** actual one- and multi-file drops onto root, a nested folder and an empty list; spaces, Unicode, zero bytes, large resumable file, collision, file removed mid-transfer, unsupported drop, lost access and partial cancellation. Compare uploaded bytes and confirm all originals remain. Existing internal moves, sweep selection and the Upload picker must still work. Mobile keeps its native picker.

## 5. Ask whether to copy the search index

- In `ui/panels.slint::MovePicker`, replace the automatic-index promise with **Copy existing search indexes?** and explicit **Yes / No** choices for Make a copy only. Require an answer before **Copy here**. Ask once for a file, folder or multi-selection. Explain that Yes copies available indexes independently; No copies only the files and allows indexing later. Keep the inherited-access warning. Do not show this question on Move or confuse it with upload indexing.
- Carry the choice through `ui/state.slint`, `src/lib.rs`, `src/drive/destination.rs`, `src/drive/copies.rs` and `src/api/copies.rs`. Preserve it while navigating destinations, clear it for a new operation, and send `copy_index: true` or `copy_index: false` on `POST /copies`. Preserve the exact body and request ID on uncertain retries. A changed answer is a new request. An older server may reject the field; explain that an upgrade is needed, never retry without it.
- Refresh destination metadata after publication. No should show **Not indexed**, not **Failed**. Yes uses the actual destination status; show retry only for a real failure. Never emulate cloning with a second indexing request. Keep `ui/copies.slint` guidance consistent.
- **Verify:** Yes, No, cancel, changing destinations, mixed nested folders, repeated submission, lost response, reconnect, old server and source deletion after completion. Check search and chat against the copy's ID and confirm Move never sends this flag.

## 6. Display folder sizes like file sizes

Read `folder_size_bytes` from `GET /nodes` and `GET /nodes/{id}` in `src/api.rs`. Keep file `size` separate: transfer and preview code use it for byte ranges. Format folder totals through the existing `src/presentation.rs::size` helper. A real zero is **0 B**; unavailable metadata is **—**, never a fabricated zero.

Use the existing Size column in wide `ui/files.slint` rows. In compact rows and `ui/panels.slint` Details, replace the folder-only label with **Folder · size**. Show the server's recursive total of completed files, not a client-side traversal. Refresh after upload completion, move, copy and delete. Verify empty, nested, large and shared folders, incomplete uploads, old servers and narrow windows.

## 7. Display owner names instead of IDs

Decode `owner_username` alongside `owner_id` in `src/api.rs`. Use the username in `src/presentation.rs::entry`, shared Details and `src/drive/scope.rs::location`, which currently formats a shortened owner UUID. Keep **You** for owned items. Use visible paths or a separate item discriminator for duplicate names; never expose a hidden parent. If an old server omits the username, show **Owner unavailable**, not the UUID. Continue using IDs for permissions, identity and requests.

**Verify:** two owners sharing identically named files, direct and inherited shares, scope picker and selected locations, an owned copy, long names and revoked access. Display labels must never enable owner-only actions.

## 8. New account passwords: 12–20 characters

In `ui/login.slint` and `src/api/transport.rs`, keep the existing minimum of 12 and lower the maximum to 20 for **registration only**. Update the guidance and validation together. Count Unicode grapheme clusters as the backend does. Do not trim, normalize, truncate or impose a shared field maximum that blocks legacy login. Leave optional public-link passwords alone.

**Verify:** reject 11 and 21; accept 12 and 20. Cover combining marks, emoji, pasted passwords and a pre-upgrade login longer than 20. Check the message on both compact and wide registration screens and ensure server rejections remain visible.

## 9. Delivery and removal of old plans

- Ship local tooltip and gesture changes independently. Deploy the [backend changes](../cloud-storage/FILE_MANAGEMENT_PLAN.md) before relying on copy options, new metadata or registration bounds. Exercise focused Rust tests for selection, transport, scope, presentation, copy retries and transfer state. Use Slint MCP for visual checks at 320×568, 390×844 and 1100×740. Verify native mouse, real external drops and mobile gestures separately.
- Retain current build and native QA instructions in maintained project guidance. Remove **`FEATURE_PLAN.md` and `SEARCH_AND_SHARING_PLAN.md`** from this repository as part of implementation. Update references in both repositories, keep `.omp/RULES.md` and this plan, and check remaining links. Do not remove unrelated Markdown or vendored documentation.
