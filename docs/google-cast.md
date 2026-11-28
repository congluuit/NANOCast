# Cast tới Chromecast có sẵn trong TV (Phase 4, crate `nanocast-cast`)

Đường dự phòng khẩn cấp (cáp HDMI hỏng, TV chưa cài receiver NANOCast): TV nào có
**Chromecast built-in / Google TV / Android TV** hoặc cắm dongle Chromecast đều nhận được hình,
**không phải cài gì trên TV**. Trễ hơn receiver riêng của NANOCast, nhưng chạy ngay.

Chạy trên **Windows và macOS** (Linux chưa có). Trên Mac, Chrome cast được mà NANOCast báo lỗi
là chuyện của các bản trước 2026-11: nay macOS dùng cùng đường B / đường A như Windows, chỉ khác
phần chụp màn hình và mã hoá (xem mục "macOS" bên dưới).

So với nút "Truyền màn hình" có sẵn trong Chrome: NANOCast gửi **1080p 60 khung/s** (Chrome:
1080p30 hoặc thấp hơn), bitrate mặc định **12 Mbps** (Chrome khoảng 5 Mbps), dùng encoder phần
cứng không có B-frame, chia gói RTP đều theo tốc độ đường truyền (không dồn cả khung một lúc),
và tự giữ hình ổn định khi màn hình đứng yên (khung lặp mỗi 250 ms). Tất cả đổi được qua `CastConfig`.

## Cách hoạt động

```
nanocast ─────mDNS _googlecast._tcp──▶ tìm TV (TXT fn = tên, md = model, id)
     │
     ├─ TLS tới TV:8009, khung = u32 big-endian + protobuf CastMessage (cast_channel.proto)
     │    tp.connection CONNECT/CLOSE · tp.heartbeat PING/PONG 5 s · receiver LAUNCH/STOP/GET_STATUS
     │
     ├─ Đường B (mặc định): Cast Streaming, giống Chrome mirroring
     │    LAUNCH 0F5096E8 → OFFER (H.264 + Opus, SSRC, aesKey/aesIvMask) → ANSWER (cổng UDP)
     │    khung mã hoá AES-128-CTR → gói RTP kiểu Cast → UDP tới TV
     │    RTCP: PC gửi Sender Report 0,5 s; TV gửi Cast feedback (ACK/NACK → gửi lại gói), PLI → keyframe
     │
     └─ Đường A (dự phòng): Default Media Receiver (CC1AD845)
          PC mở HTTP :47900, phục vụ /live.mp4 = fMP4 live (ftyp+moov, rồi moof+mdat từng khung)
          LOAD contentId=http://<ip-PC>:47900/live.mp4, video/mp4, streamType LIVE
```

- `CastSession::start` thử đường B; nếu TV không mở được ứng dụng mirroring, không trả
  ANSWER, hoặc không gửi RTCP nào trong 5 s sau khi nhận hình thì dừng ứng dụng đó và chuyển
  sang đường A. Ép một đường bằng `NANOCAST_CAST_MODE=mirroring` hoặc `media`.
- Kích thước gửi đi tối đa 1920×1080, giữ tỉ lệ màn hình (`CastConfig::capped`, `MAX_SIZE`):
  Retina 2880×1800 thành 1728×1080, màn 4K thành 1920×1080. Chrome cũng chỉ mirror tối đa 1080p.
- Mirroring ở trên 30 khung/s mà TV từ chối (lỗi OFFER/ANSWER hoặc không có RTCP) thì thử lại
  một lần ở 30 khung/s rồi mới chuyển sang đường A. GUI hiện đã gửi tối đa 30 khung/s.
- Hình trên Windows: capture WGC + chuyển NV12 trên GPU + Media Foundation H.264 (Main, CBR,
  không B-frame) lấy từ `nanocast-win`. Trên macOS: ScreenCaptureKit + VideoToolbox lấy từ
  `nanocast-mac` (`video_mac.rs`). Keyframe: đường A ít nhất mỗi 1 s (trình phát cần keyframe để bắt đầu);
  đường B mỗi 2 s, hoặc ngay khi TV báo mất hình (PLI, checkpoint đứng yên).
- Tiếng: WASAPI loopback (cpal) trên Windows; trên macOS là tiếng hệ thống do ScreenCaptureKit
  tap ngay trong stream hình (`AudioTap`, macOS 13+). Thời điểm của từng khối âm thanh do đồng hồ của phiên quyết
  định (không theo card âm thanh), nên dòng thời gian không bao giờ dừng khi máy im lặng; tắt
  tiếng = gửi khối im lặng. Đường A: AAC-LC 48 kHz stereo 160 kbps (bộ mã hoá AAC có sẵn trong
  Windows qua Media Foundation). Đường B: Opus 20 ms 128 kbps.
- fMP4 do NANOCast tự ghép (`fmp4.rs`, không cần ffmpeg): `avc1` + `avcC` lấy SPS/PPS từ keyframe
  đầu tiên, `mp4a` + `esds`, `mvex/trex`; mỗi khung hình là một fragment `moof` (`tfhd`
  default-base-is-moof, `tfdt` v1 = thời điểm capture, `trun` có duration/size/flags) + `mdat`
  AVCC; tiếng 3 khung AAC một fragment. HTTP chunked, không Content-Length. Khách mới nhận init
  segment rồi bắt đầu từ keyframe kế tiếp; khách chậm (hàng đợi đầy) nhảy tới keyframe sau.
- `stats()`: fps, Mbps, đường đang dùng, `latency_ms` = encode + (độ trễ phát mà TV báo khi
  mirroring, hoặc khoảng cách giữa khung mới nhất và vị trí trình phát khi dùng đường A, hỏi
  `GET_STATUS` mỗi 2 s), `connected`, thông báo tiếng Việt.

## Hạn chế

- **Đường A trễ khoảng 2–3 s**: trình phát (Chrome trên PC, trình phát Cast trên TV) tự giữ bộ đệm
  rồi phát đúng tốc độ thực, nên độ trễ đứng yên ở mức bộ đệm lúc bắt đầu. Không seek được để
  đuổi kịp: luồng live không có chỉ mục, seek làm trình phát rối (đã thử trong Chrome).
- **Đường A cần TV kết nối ngược về PC** (HTTP cổng TCP 47900, hoặc cổng ngẫu nhiên nếu 47900
  bận). Wi-Fi để chế độ **Public** thì Tường lửa Windows chặn: phải đặt mạng là **Riêng tư
  (Private)** và bấm "Cho phép" khi Windows hỏi lần đầu. Lỗi này được báo rõ ("TV không tải
  được hình từ máy tính… Tường lửa Windows"). Đường B không cần mở cổng: TV chỉ trả RTCP về
  đúng cổng UDP mà PC đã gửi đi.
- Phải có keyframe định kỳ (đường A 1 s): bitrate tốn hơn một chút so với receiver NANOCast (ở
  đó keyframe chỉ được gửi khi TV yêu cầu).
- Cast session bắt đầu với `audio: false` thì đường A không có track âm thanh; bật lại giữa
  chừng không có tác dụng cho tới lần cast sau. Bắt đầu với âm thanh rồi tắt thì ổn (gửi im lặng).
- Windows và macOS. Linux trả lỗi "chưa hỗ trợ" (GUI hiện thông báo cài app NANOCast lên TV).
- macOS: đường A **chưa có tiếng** (chưa nối bộ mã hoá AAC của AudioToolbox); thông báo trạng
  thái ghi rõ điều này. Đường B có tiếng Opus như Windows.
- Không xác thực thiết bị (device auth): bỏ qua kiểm tra chứng chỉ TLS tự ký của TV. Trên mạng
  LAN, kẻ giả làm "TV" cũng chỉ nhận được hình mà người dùng đã chọn cast tới nó.
- Loa thông minh (Nest Mini…) xuất hiện trong danh sách nhưng không có màn hình: mirroring báo
  `LAUNCH_ERROR`, đường A báo `LOAD_FAILED`. GUI nên lọc theo model hoặc hiện thông báo đó.

## macOS

Crate dùng lại nguyên phần không phụ thuộc nền tảng (`channel`, `mirror`, `fmp4`, `http`,
`discovery`) và cùng `session.rs` với Windows (trước đây tên `winsession.rs`). Phần riêng:

| | Windows | macOS |
|---|---|---|
| Hình | `video.rs`: WGC + NV12 + Media Foundation H.264 | `video_mac.rs`: ScreenCaptureKit (NV12, scale trên GPU) + VideoToolbox H.264 |
| Khung lặp khi màn hình đứng yên | mỗi 250 ms | mỗi 250 ms (gửi lại CVPixelBuffer cuối) |
| Tiếng | `sound.rs` WASAPI loopback | `sound.rs` đọc `AudioTap` của stream hình (macOS 13+) |
| AAC (đường A) | Media Foundation (`aac.rs`) | chưa có, đường A không có tiếng |
| `SourceSpec::Monitor(0)` | màn hình chính | màn hình chính (`CGMainDisplayID`) |
| `SourceSpec::Monitor(n)` | `MonitorInfo::index` của `nanocast_win` | `MonitorInfo::index` của `nanocast_mac` (thứ tự display của ScreenCaptureKit, từ 1) |
| `SourceSpec::Window(id)` | HWND | CGWindowID |

Quyền: cần **Ghi màn hình** (Screen Recording) như khi cast tới receiver NANOCast; thiếu quyền thì
lỗi "không tìm thấy màn hình nào (NANOCast đã có quyền Ghi màn hình chưa?)". Đường A cần TV tải
được `http://<ip-Mac>:47900/live.mp4`: nếu Tường lửa macOS bật, hãy cho NANOCast nhận kết nối
đến. Đường B không cần mở cổng.

## Đã / chưa kiểm chứng (macOS, 2026-11-28)

Đã kiểm chứng trên Mac (Apple Silicon, macOS 26, Rust 1.100):
- `cargo build` và `cargo test` cho `nanocast-cast` (18 test, thêm test giới hạn 1080p),
  `nanocast-mac`, `nanocast` (GUI). `cargo build --workspace --exclude spike-win` và
  `cargo test --workspace --exclude spike-win --exclude nanocast-win` sạch (hai crate đó chỉ
  build được trên Windows: `spike-win` phụ thuộc `windows-capture` không điều kiện, các example
  của `nanocast-win` không có `cfg(windows)`).
- `cast_preview` chạy được tới bước chụp màn hình; từ terminal không có quyền Ghi màn hình nên
  dừng với đúng thông báo lỗi tiếng Việt.

Chưa kiểm chứng: hình và tiếng thật trên TV từ Mac (cả hai đường), chạy trong `.app` có quyền
Ghi màn hình, việc giữ một CVPixelBuffer để lặp khung có làm ScreenCaptureKit rớt khung không
(`queueDepth` 3; nếu fps thấp thì tăng `QUEUE_DEPTH` trong `nanocast-mac`).

## Đã / chưa kiểm chứng (Windows, 2026-10-20)

Đã kiểm chứng:
- `cargo build --release -p nanocast-cast`, `cargo test -p nanocast-cast` (17 test: protobuf
  khớp mã hoá tay, TXT mDNS, cấu trúc hộp init segment/fragment và data offset, Annex B → AVCC,
  ASC AAC, HTTP chunked bắt đầu từ keyframe, OFFER/ANSWER, AES-CTR khớp vector chuẩn, gói RTP
  Cast, Sender Report/NTP, phân tích Cast feedback + PLI, **loopback UDP**: ráp gói, giải mã ra
  đúng khung, NACK → gửi lại đúng gói), `cargo clippy` sạch, cả workspace build release.
- **Đường A trong Chrome trên PC** (`cargo run --release -p nanocast-cast --example cast_preview`,
  mở `http://127.0.0.1:47901/`): 1920×1080, 60 khung/s khi màn hình chuyển động, 8–12 Mbps,
  hình + tiếng AAC đều được decode, độ trễ bộ đệm **2,28 s ổn định suốt hơn 100 s, 0 khung rớt**;
  `currentTime` của Chrome giữ đúng `tfdt` (không quy về 0), khớp cách ước lượng trễ.
- **Kênh Cast v2 trên thiết bị thật** (Google Nest Mini cùng mạng, `cast_probe --status`, `cast_tv`):
  mDNS tìm thấy, TLS 1.2, CONNECT, heartbeat, GET_STATUS, LAUNCH Default Media Receiver, LOAD
  được nhận; LAUNCH mirroring bị từ chối (`SYSTEM_ERROR`, loa không có màn hình) → **tự chuyển
  sang đường A đúng thiết kế**; LOAD_FAILED vì Wi-Fi của máy thử ở chế độ Public (tường lửa
  chặn cổng 47900) → báo lỗi tường lửa như mong muốn; STOP + CLOSE khi dừng.

Chưa kiểm chứng (không có TV Chromecast/Google TV bật trên mạng lúc làm):
- Hình thật trên TV qua cả hai đường; độ trễ đường A trên TV; đường B (mirroring) trên thiết bị thật:
  định dạng OFFER (tên trường theo openscreen `offer_messages.cc`), payload type 96/127, nonce
  AES, có cần RTCP XR hay `rtpExtensions` không, TV có nhận 1080p60 không (nếu TV chỉ nhận 30
  khung/s thì có thể đặt `CastConfig::fps = 30`).
- Âm thanh thật trên TV (đường A: AAC trong fMP4; đường B: Opus).
- Chạy dài (90 phút), Wi-Fi yếu (NACK/keyframe khi mất gói thật).

## Thử nhanh

```bash
cargo run --release -p nanocast-cast --example cast_probe -- 5 --status
```

```bash
cargo run --release -p nanocast-cast --example cast_preview -- 120
```

```bash
cargo run --release -p nanocast-cast --example cast_tv -- "Tên TV" 60 --fps=30
```

Trên Mac, chạy từ terminal thì quyền Ghi màn hình thuộc về ứng dụng terminal: bật quyền đó cho
Terminal (hoặc iTerm) rồi mở lại terminal trước khi thử `cast_preview` / `cast_tv`.

Biến môi trường: `NANOCAST_CAST_MODE=mirroring|media` (ép đường), `NANOCAST_CAST_DELAY_MS`
(độ trễ phát đề nghị cho mirroring, mặc định 300), `NANOCAST_CAST_MUTE=1` (bắt đầu với âm thanh
tắt, để thử trên loa), `NANOCAST_CONVERT=cpu` (chuyển NV12 trên CPU, chỉ Windows).
