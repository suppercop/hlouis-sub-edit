# UI glossary (English ↔ Vietnamese)

One term per concept for every user-visible string in `crates/i18n-catalog/locales/en.ftl` and
`vi.ftl`. Approved by the owner on 2026-12-14 (W22 D17). New strings must use these words;
`crates/i18n-catalog/tests/w22_glossary.rs` locks the terms that were inconsistent before.
Keep technical ASS names and values untranslated (`\pos`, `PlayResX`, `BorderStyle`,
`[Script Info]` keys, YCbCr Matrix names such as `TV.709`; the `"None"` option is displayed as
`Không dùng` in Vietnamese while storing `"None"`), and keep **Style** as the ASS term.

## Menus (menu bar)

| English | Tiếng Việt | Notes |
|---|---|---|
| File | Tệp | |
| Edit | Chỉnh sửa | |
| Subtitle | Phụ đề | |
| Timing | Thời gian | Also the Preferences page "Timing". |
| Video | Video | |
| Audio | Âm thanh | |
| Automation | Tự động hóa | |
| View | Hiển thị | |
| Help | Trợ giúp | Menu and footer button. |
| Recent | Tệp gần đây | |
| Theme | Chủ đề | View → Theme (Light, Dark, Aqua Splash, Follow Windows). Never "Giao diện". |
| Language | Ngôn ngữ | |
| Preferences | Tùy chọn | |
| Hotkeys | Phím tắt | |
| Layout presets | Bố cục mẫu | "Bố cục" is used only for window layout. |

## Preferences pages

| English | Tiếng Việt |
|---|---|
| General | Chung |
| Audio | Âm thanh |
| Video | Video |
| Interface | Giao diện (only this concept; never "Bố cục") |
| Timing | Thời gian |
| Spelling | Chính tả |
| Advanced | Nâng cao |
| Autosave & Backup | Tự động lưu & sao lưu |
| Eye Comfort | Bảo vệ mắt |
| Opt-in update check | Cho phép kiểm tra cập nhật |
| Local (system code page) | Mặc định hệ thống |

## Preferences settings

| English | Tiếng Việt | Notes |
|---|---|---|
| Minimum undo steps | Số bước Undo tối thiểu | General page. Always keeps at least this many steps; keeps more while within the undo memory budget. Hint: "Luôn giữ ít nhất N bước; nếu còn trong giới hạn bộ nhớ thì giữ thêm." (N = the value). |

## Subtitle grid and edit box

| English | Tiếng Việt |
|---|---|
| Layer | Lớp |
| Start | Bắt đầu |
| End | Kết thúc |
| Style | Style |
| Actor | Nhân vật |
| Effect | Hiệu ứng |
| Text | Nội dung |
| Left / Right / Vertical margin | Trái / Phải / Dọc |
| Comment | Ghi chú |
| Time / Frame | Thời gian / Khung hình |

## Styles

| English | Tiếng Việt |
|---|---|
| Style | Style (ASS term, kept as is) |
| Styles Manager | Quản lý Style |
| Style Editor | Chỉnh sửa Style |
| Sort / paste by style | Kiểu (Style) |

## Video and audio

| English | Tiếng Việt |
|---|---|
| Keyframes | Khung hình khóa |
| Timecodes | Bảng mã thời gian |
| Frame | Khung hình |
| HDR Mode | Chế độ HDR |
| Spatial Sound | Âm thanh không gian |
| Waveform / Spectrum | Dạng sóng / Phổ |

## Dialog buttons

| English | Tiếng Việt |
|---|---|
| OK | Đồng ý |
| Cancel | Hủy |
| Apply | Áp dụng |
| Close | Đóng |
| Save / Don't Save | Lưu / Không lưu |
| Open | Mở |
| Browse... | Chọn... |
| Import... | Nhập... |
| Delete | Xóa |
| Reset to Defaults | Khôi phục mặc định |
| Close window (title-bar X) | Đóng cửa sổ |

## Menu paths in help text

Help texts, tooltips and the user guide (`docs/user/vi`) name a menu path as `Menu -> Item`
with the exact labels above (for example `Hiển thị -> Chủ đề`). Checked by
`crates/i18n-catalog/tests/w22_glossary.rs` (theme path) and
`crates/ui-shell/tests/w21_prefs_help_menu_paths.rs` (Preferences paths against the real menu bar).
