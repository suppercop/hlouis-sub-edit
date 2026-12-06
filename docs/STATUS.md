# Trạng thái dự án

Cập nhật lần cuối: 2026-11-27 13:40 (giờ VN)

## Người điều hành hiện tại

Trống (Claude chính sắp hết hạn mức 5 giờ, Claude thứ hai có thể tiếp quản)

## Đang chạy

- **PR #1 (`phase-0`)**: đã sửa theo review (47e7833, a27603a), CI xanh, merge được. **Chưa merge.**
- **PR #2 (`perf-budget`)**: CI xanh. RAM private khoảng 360–400 MiB (trước là 921 MB), hết vẽ lại khi rảnh, benchmark Criterion và cổng CI chặn khi chậm đi quá 10%. Số liệu do agent tự đo. **Agent đang rebase PR #2 lên phase-0 mới** (model high).
- **Nhánh `phase-1`** (76c0818): crate `ass-core` (do Gemini Neon web viết, Claude áp và sửa). Đọc rồi ghi file golden-ass thật (6.865 dòng do Aegisub 3.5.1 lưu) ra giống hệt từng byte. Đọc 20k dòng 6,9 ms, ghi 5 ms, undo 53 µs. **Agent KHÔNG áp lại ass-core.patch.**
- Updated status summary (`n9.1` native dependencies via `native-deps-v2`, active W10/W11 stabilization & UI/UX upgrades). Historical notes below are superseded by `docs/scope-audit.md`, `docs/hw-video-report.md`, and `docs/instant-open-report.md`.
- **FFmpeg / Native bundle**: pinned to `n9.1-7-gb19b76de55` (`native-deps-v2`) with `BestSource` (`R23`) and `FFMS2` (`5.1.2`).
- **Gemini Neon web**: một lượt lớn, 5 patch áp theo thứ tự: 1 `ass-core-followups` (CRLF/LF lẫn lộn, Windows-1258 câu ngắn, che raw_line, fixture dạng văn bản), 2 `ass-tools` (Shift Times, Find & Replace, Select Lines, Join/Split, TPP, Resample, karaoke split/join), 3 `keyframes`, 4 `fonts-check`, 5 `mkv-subs` (đọc phụ đề MKV không giới hạn track; test nhiều track MKV trong giới hạn ≤ 3 s). Đề bài 1–4: `gemini-web-review\PROMPT-PHASE1-FOLLOWUP.txt`; đề bài 5 trong thread dự án.

## Bước kế tiếp

1. Rebase PR #2 xong và CI xanh: test lại trên máy bằng bản release (RAM private, CPU khi rảnh, phát 60 s trên máy rảnh, Loop, Ctrl+Z ở ô edit), so với số agent đo.
2. Báo chủ dự án merge PR #1 trước, rồi PR #2.
3. Khi có patch của Neon: áp vào nhánh tương ứng trong worktree riêng (chỉ bỏ CR ở các file code, giữ CRLF trong `tests/fixtures`). Chạy fmt, clippy, test, golden test (`HLOUIS_GOLDEN_DIR`), và test MKV multi-track, rồi mở PR.
4. Autosave, audio/video UI, `BestSource` + D3D11VA hardware preview, `Subtitle`/`Timing` dialogs, and spellcheck/karaoke pipelines are now integrated in `crates/`; see `docs/scope-audit.md` and [`AGENTS.md`](../AGENTS.md) for current details.
5. Golden-ass: hiện có 1 file. Có thể thêm file karaoke, file có font nhúng hoặc vector, và một file nhỏ.

## Đang chờ chủ dự án

- Merge PR #1 rồi PR #2 khi Claude báo sẵn sàng.
- (tùy chọn) Gõ thử Telex có sẵn của Windows trong ô edit (đã tắt UniKey).

## Đã quyết định

- UI theo Aegisub 3.2.2 cổ điển; ẩn cột Actor và Margin; panel đổi kích thước được và nhớ kích thước.
- FFmpeg LGPL `n9.1` (`native-deps-v2`), BestSource mặc định cho video/audio với FFMS2 fallback.
- **Từ 2026-11-27 18:09:** Claude chỉ điều hành và review, không gọi agent con Claude (Sonnet/Opus) để viết code. Mọi việc code giao cho Gemini: **ưu tiên Neon web** cho mọi việc viết được và test được ngoài Windows (logic, UI egui, test, tài liệu), vì Neon mạnh hơn và hạn mức dồi dào hơn. **Hydrogen (`agy`)** chỉ nhận việc bắt buộc phải có máy Windows: build và thư viện native (C++, DLL), ráp patch của Neon, chạy và đo trên máy thật, sửa CI Windows. Hạn mức Claude giữ cho điều hành.
- Việc lặt vặt chạy `gemini-4-hydrogen-high`; thiết kế và việc khó chạy `xhigh`.
- Code logic thuần có thể giao Gemini 4 Neon web viết patch; `agy` chỉ ráp, build và test trên Windows.
