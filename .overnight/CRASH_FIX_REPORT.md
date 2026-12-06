# Laporan Perbaikan Crash S1 `plasmashell` (SHM Split-FFI Race)

## TL;DR
1. **Penyebab [TRACED + PROVEN]:** Jalur lama memanggil `nativis_get_format` -> `nativis_get_pixels` -> `nativis_get_width`/`nativis_get_height` secara terpisah di balik seqlock 5-spin; saat producer menulis frame 4K NV12 (~12,44 MB), pembaca gagal 5 spin lalu jatuh ke buffer hitam seukuran item (`1920×1080×4 = 8.294.400` byte), sementara `get_width/height` membaca frame `3840×2160` berikutnya -> `glTexImage2D` membaca `33.177.600` byte (`SIGSEGV`).
2. **Perbaikan ABI [TRACED]:** Seluruh pemanggilan terpisah diganti dengan satu panggilan snapshot atomik `nativis_acquire_frame(ctx, force_rgba, *mut NativisFrameView) -> u32` (`struct_size=176`, `abi_version=1`) di `nativis-v2-core` (Wayland) dan `nativis-v1-core` (X11), memakai retry berbatas `MAX_SEQLOCK_RETRY = 2ms` (64 spin + `yield_now`).
3. **Perbaikan C++ [TRACED]:** Pada status selain `READY`, `NativisItem::updatePaintNode` mempertahankan `oldNode` (tanpa menyentuh GL/kedipan hitam) jika sudah ada frame, atau memakai `QSGSimpleRectNode` hitam opak (`alpha=255`) pada cold-start, dilacak via `ActiveNodeKind` + guard `len >= stride * height` & `GL_UNPACK_ROW_LENGTH` sebelum setiap `glTexImage2D`/`glTexSubImage2D`.
4. **Status verifikasi [PROVEN / UNVERIFIED]:** Seluruh test Rust workspace (`54 passed, 0 failed`, stress `1.000.000` panggilan di release) dan build bundle Wayland Qt6 lulus; kompilasi C++ Qt5 (X11) dan uji langsung sesi `plasmashell` aktif berstatus **UNVERIFIED** (header Qt5 Quick tidak terpasang & sesi desktop pemilik tidak disentuh).

---

## Ringkasan Commit (`fix/plugin-frame-snapshot` dari `main` `d295b76`)

| Commit | Ringkasan | Berkas |
|---|---|---|
| `9acdd82` | `fix(plasma): add single-snapshot nativis_acquire_frame C ABI and bounded seqlock retry` | `nativis-platform/kde-wayland/plasma-plugin/src/lib.rs`, `nativis-platform/kde-x11/plasma-plugin/src/lib.rs` |
| `2f6711b` | `fix(cpp): migrate Wayland & X11 NativisItem to nativis_acquire_frame with GL guards` | `nativis-platform/kde-wayland/plasma-plugin-qml/nativisitem.{h,cpp}`, `nativis-platform/kde-x11/plasma-plugin-qml/nativisitem.{h,cpp}` |
| Commit laporan | `docs(report): add S1 crash fix report for plasmashell SHM race` | `.overnight/CRASH_FIX_REPORT.md` |

---

## Bukti T1: Reproduksi Sebelum & Sesudah Perbaikan

### Sebelum perbaikan (PROVEN pada `main` `d295b76` + test reproduksi sementara `test_t1_repro_split_ffi_race_under_4k_write`)
Producer 4K NV12 (`3840×2160`) menulis `sequence` ganjil, tidur `2ms` (jendela penulisan), lalu menulis `sequence` genap; consumer meniru urutan C++ `nativis_begin_frame(1920, 1080)` -> `get_format` -> `get_pixels` -> `get_width` -> `get_height`:

- `cargo test -p nativis-v1-core test_t1_repro_split_ffi_race_under_4k_write -- --nocapture` -> **FAILED**:
  `thread 'tests::test_t1_repro_split_ffi_race_under_4k_write' panicked at nativis-platform/kde-x11/plasma-plugin/src/lib.rs:1633:21:`
  `T1 RACE REPRODUCED at iter 8: C++ glTexImage2D would read 33177600 bytes (3840x2160x4) from fallback_buffer of 8294400 bytes!`
- `cargo test -p nativis-v2-core test_t1_repro_split_ffi_race_under_4k_write -- --nocapture` -> **FAILED**:
  `T1 RACE REPRODUCED at iter 1: C++ glTexImage2D would read 33177600 bytes (3840x2160x4) from fallback_buffer of 8294400 bytes!`

### Sesudah perbaikan (PROVEN pada `2f6711b`)
Test pengganti `test_t1_snapshot_invariants_under_concurrent_4k_write` memverifikasi setiap snapshot `READY` memenuhi:
- `struct_size == 176`, `abi_version == 1` (`test_frame_view_abi_layout`),
- `p.len >= p.stride * p.height` dan rentang `[p.data .. p.data + p.len)` berada di dalam mapping `pinned_shm` (atau `fallback_buffer` berdimensi snapshot saat `force_rgba=1`),
- status `NOT_READY` tidak pernah mengembalikan pointer non-null:
- `nativis-v1-core`: **14 passed; 0 failed; 1 ignored**
- `nativis-v2-core`: **14 passed; 0 failed; 1 ignored**

---

## Matriks Baseline vs Setelah Perbaikan

| Pemeriksaan | Baseline (`main` `d295b76`) [PROVEN] | Setelah Perbaikan (`2f6711b`) [PROVEN] |
|---|---|---|
| `cargo fmt --check` | Exit `0` (`FMT_OK`) | Exit `0` |
| `cargo clippy --workspace --all-targets -- -D warnings` | Exit `0` (0 warnings) | Exit `0` (0 warnings) |
| `cargo test --workspace` | **42 passed, 0 failed** (0 ignored) | **54 passed, 0 failed, 2 ignored** |
| — `nativis-v1-core` | `8 passed, 0 failed` | `14 passed, 0 failed, 1 ignored` |
| — `nativis-v2-core` | `8 passed, 0 failed` | `14 passed, 0 failed, 1 ignored` |
| — Crate workspace lain (9 crate dengan test) | `26 passed, 0 failed` | `26 passed, 0 failed` |
| `cargo test --release -p nativis-v2-core test_t6_stress_8_consumers_1m_manual -- --ignored --nocapture` | Tidak ada (baru ditambah) | `[T6 STRESS] total_calls=1000000 ready_calls=1000000 elapsed=48.981486ms` (**ok**) |
| `cargo test --release -p nativis-v1-core test_t6_stress_8_consumers_1m_manual -- --ignored --nocapture` | Tidak ada (baru ditambah) | `[T6 STRESS] total_calls=1000000 ready_calls=1000000 elapsed=42.152855ms` (**ok**) |
| `cargo run -p xtask -- bundle-kde-wayland` | Exit `0`, build Qt6 `.so` sukses | Exit `0`, `[100%] Built target nativisplugin` (0 errors) |

Rincian hasil per crate pada `cargo test --workspace` terbaru (`2f6711b`):
`nativis_bootstrapper`: 2, `nativis_event`: 1, `nativis_ipc`: 4, `nativis_platform_wayland`: 1, `nativis_platform_windows`: 3, `nativis_plugin_image`: 2, `nativis_plugin_video`: 4, `nativis_runtime`: 5, `nativis_transport_shm`: 4, `nativis_v1_core`: 14 (+1 ignored), `nativis_v2_core`: 14 (+1 ignored).

---

## Analisis Kode Terkait & Pencegahan Regresi (TRACED)

- **Grep konsumen FFI seluruh repo [PROVEN]:** Pencarian seluruh pemanggil `nativis_begin_frame`, `nativis_get_pixels`, `nativis_get_width`, `nativis_get_height`, `nativis_get_format`, `nativis_get_plane_count`, `nativis_get_plane`, `nativis_get_frame_id`, dan `nativis_render` hanya ditemukan di `kde-wayland/plasma-plugin-qml/nativisitem.{h,cpp}`, `kde-x11/plasma-plugin-qml/nativisitem.{h,cpp}`, serta unit test kedua crate tersebut. Export lama dihapus dari ABI publik agar tidak ada pemanggil terpecah yang tersisa.
- **Anti-transparansi cold-start (`5ad60ba` / F-021) [TRACED]:** Di `kde-wayland/plasma-plugin-qml/nativisitem.cpp` dan `kde-x11/plasma-plugin-qml/nativisitem.cpp`, `ensureOpaquePlaceholderNode` mengembalikan `QSGSimpleRectNode(rect, QColor(0, 0, 0, 255))` (DOC: header `/usr/include/qt6/QtQuick/qsgsimplerectnode.h`) jika `acquireStatus != NATIVIS_FRAME_STATUS_READY` saat `oldNode == nullptr`, sehingga `updatePaintNode` tidak pernah mengembalikan `nullptr` sebelum frame pertama tersedia dan tidak mengalokasikan buffer RGBA besar.
- **Keamanan cast node saat ganti pipeline NV12 <-> RGBA <-> Placeholder (`8f9ddab`) [TRACED]:** `bool m_nv12Active` diganti menjadi enum `ActiveNodeKind { None, Placeholder, Nv12, Rgba }`. `static_cast<QSGGeometryNode*>` / `static_cast<QSGSimpleTextureNode*>` / `static_cast<QSGSimpleRectNode*>` hanya dilakukan bila `oldNode != nullptr && m_activeNodeKind == jenisTarget`; saat berganti jenis node, `oldNode` dihapus dulu.
- **Guard GL T4 [TRACED]:** Sebelum setiap `glTexImage2D`/`glTexSubImage2D` (dan `QImage` pada jalur alloc RGBA X11), C++ memverifikasi pointer non-null, dimensi `> 0 && <= INT_MAX`, `stride` kelipatan ukuran texel (`% 2 == 0` untuk UV `GL_RG8`, `% 4 == 0` untuk RGBA), `len >= stride * height`, serta mereset `GL_UNPACK_ROW_LENGTH = 0` dan `GL_UNPACK_ALIGNMENT = 4` setelah upload. Kegagalan dicatat via `qWarning` dengan batas minimal 5 detik per jenis peringatan.

---

## Item `UNVERIFIED`

1. **Kompilasi & link C++ KDE X11 (`nativis-platform/kde-x11/plasma-plugin-qml/nativisitem.{h,cpp}`) [UNVERIFIED]:** Header Qt5 Quick (`/usr/include/qt5/QtQuick`) tidak terpasang di mesin ini. Perubahan disusun identik secara logika dengan Wayland serta memakai tipe Qt5 standar (`QSGSimpleRectNode`, `QImage(const uchar*, int, int, int, QImage::Format)`, `GL_UNPACK_ROW_LENGTH`), tetapi belum dikompilasi oleh CMake Qt5.
2. **Eksekusi langsung di `plasmashell` / KWin GPU [UNVERIFIED]:** Sesuai batasan, plugin di `~/.local/share/plasma/wallpapers/` dan proses `plasmashell` yang berjalan tidak disentuh. Keberhasilan menghilangkan SIGSEGV di runtime nyata Qt SceneGraph / Mesa menunggu verifikasi manual pemilik.

---

## Evaluasi Risiko Tearing (Tanpa Implementasi Tambahan)

- **Batas jaminan seqlock saat ini [TRACED + INFERRED]:** `nativis_acquire_frame` memvalidasi header konsisten *sebelum* mengembalikan pointer, dan mem-pin `Arc<ShmSurface>` di `pinned_shm` hingga `nativis_end_frame`, sehingga pointer SHM dijamin tetap terpeta dan aman terhadap out-of-bounds/`SIGSEGV` meskipun producer memperbesar SHM. Namun karena hanya ada **1 slot SHM aktif** pada `ShmSink`, jika producer mulai menulis frame `N+1` ke slot yang sama *selagi* `glTexImage2D`/`glTexSubImage2D` di `QSGRenderThread` masih menyalin ~12,44 MB frame `N` ke driver GL, gejala terburuknya adalah **visual tearing** (separuh frame lama/baru), **bukan crash memori**.
- **Opsi bila tearing teramati di sesi live (diparkir):**
  1. **Ring-buffer 2/3 slot di `nativis-core/transport-shm` + per-slot sequence/generation:** menghilangkan overlap tulis/upload tanpa lock lintas proses.
  2. **Post-upload seqlock check di consumer (C++/Rust):** membaca ulang `sequence` setelah `glTexSubImage2D`; jika berubah selama upload, jadwalkan ulang frame berikutnya tanpa menahan producer (tidak mengurangi risiko 1-frame tear, hanya memastikan frame tercemar segera tertimpa).
  Keputusan arsitektur diparkir mengikuti `AGENTS.md` (tidak menambah kompleksitas sebelum ada bukti tearing pada pengujian nyata).

---

## Keputusan Diparkir & Ketidakpastian

- **Dukungan format `P010` (`NATIVIS_FORMAT_P010 = 3`):** saat ini dikembalikan sebagai `NATIVIS_FRAME_STATUS_UNSUPPORTED_FORMAT` (logged per 5s, mempertahankan frame sebelumnya) alih-alih jatuh ke fallback gelap atau crash; rendering 10-bit GPU shader berada di luar lingkup fix S1 ini.
- **Durasi nyata jendela penulisan producer:** nilai `MAX_SEQLOCK_RETRY = 2ms` dipilih berdasarkan jendela penyalinan 4K NV12 (~1–2 ms) dan teruji menyerap jendela tulis sintetis 200 µs serta gagal cepat (`NotReady`) pada jendela >2 ms. Jika pada beban nyata CPU lambat penyalinan >2 ms, consumer akan menahan frame sebelumnya sampai wake futex frame berikutnya.

---

## Prosedur Uji Manual Pemilik (<= 10 Langkah)

1. Pasang hasil build Wayland terbaru dari `platforms/kde-wayland` ke direktori plugin Plasma user Anda (backup bundle lama bila perlu).
2. Pastikan daemon Nativis belum berjalan lalu restart `plasmashell` (`systemctl --user restart plasma-plasmashell`): pastikan wallpaper tampil **hitam solid opak** (bukan transparan/tembus).
3. Jalankan daemon Nativis dengan wallpaper video **NV12 4K (3840×2160)** dan amati beberapa menit selama pergantian scene: pastikan `plasmashell` tidak mengalami `SIGSEGV` atau kedipan hitam.
4. Uji transisi runtime ke fallback RGBA dengan `NATIVIS_DEBUG_FORCE_RGBA=1` lalu kembali ke NV12 (atau ganti sumber gambar RGBA <-> video NV12) dan pastikan tidak crash.
5. Uji restart daemon (`kill` lalu jalankan lagi daemon Nativis saat `plasmashell` tetap hidup): pastikan wallpaper pulih dalam <1 detik.
6. Uji perubahan ukuran window/resolusi panel atau layar: pastikan node tetap mengikuti `currentRect` tanpa distorsi.
7. Periksa log journal (`journalctl --user -u plasma-plasmashell -n 100`): pastikan tidak ada banjir `qWarning` per frame.
8. (Opsional untuk X11) Di mesin dengan header Qt5 Quick terpasang, bangun bundle X11 dan ulangi langkah 2–7.
