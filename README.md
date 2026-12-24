# Clippy

Lịch sử clipboard cho Linux (X11), giống `Windows + V` trên Windows. Viết bằng Rust, không cần GTK hay thư viện phát triển X11.

## Cài đặt

```bash
cargo build --release
./target/release/clippy-history install
```

Lệnh `install` không cần sudo. Nó chép app vào `~/.local/bin`, cho app tự chạy khi đăng nhập và gán phím `Super + V` (chỉ trên Cinnamon). Trên desktop khác, hãy tự gán phím tắt cho lệnh `~/.local/bin/clippy-history toggle`.

Gỡ cài đặt: `~/.local/bin/clippy-history uninstall`

## Phím tắt trong popup

| Phím | Tác dụng |
| --- | --- |
| Gõ chữ | Tìm kiếm, không cần dấu ("xin chao" tìm được "Xin chào") |
| `↑` `↓` | Chọn mục |
| `Enter` hoặc bấm chuột | Dán vào cửa sổ đang dùng |
| `Ctrl + P` | Ghim / bỏ ghim |
| `Delete` | Xóa mục |
| `Esc` hoặc bấm ra ngoài | Đóng |

## Dữ liệu

- Lưu tại `~/.local/share/clippy-history/history.db`, chỉ tài khoản của bạn đọc được, **không mã hóa**.
- Giữ 100 mục gần nhất; mục đã ghim không bị xóa tự động.
- Bỏ qua nội dung được trình quản lý mật khẩu đánh dấu (`x-kde-passwordManagerHint`). Mật khẩu copy từ app không đánh dấu vẫn bị lưu.

## Giới hạn

- Chỉ hỗ trợ X11, chưa hỗ trợ Wayland.
- Copy file trong trình quản lý file chỉ lưu đường dẫn dạng text.
- Ô tìm kiếm không nhận bộ gõ tiếng Việt; hãy gõ không dấu.
