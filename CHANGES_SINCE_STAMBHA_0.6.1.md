# Stambha 0.6.1 からの追加事項（Haswell / lavapipe 対応）

この文書は、USB スティックに入っていた **Stambha 0.6.1** の EFI から、この作業ツリーの
EFI までに加えた変更を、別の AI エディタが同じ編集を再現できるようにまとめたものです。

## 0. 前提

- 対象 PC: Toshiba ノート / Core i5-4200U / **Intel HD Graphics 4400 (Haswell, Gen7.5, 8086:0a16 rev 09)** / 8.5 GB / 1366x768
- 作業ブランチ: `haswell-port`（`origin/gpu-experimental`, commit `15e62270a` を基点）
- パッケージ版数は workspace で `0.5.0`、USB の旧 EFI は `0.6.1` と表示される（ブランド改名時の表示差）
- 目標: NVIDIA の無い Haswell で macOS を起動する。**i915 がパネルを駆動し、lavapipe (llvmpipe) が Metal デバイスを描画する**ソフトウェアスタックを追加する

古い EFI では `GPU SELECT ... not used: no driver here runs Stambha's Metal device on this Intel GPU`
→ `STELA FATAL macOS cannot run without a GPU` で停止していた。

---

## 1. Haswell を i915 に渡す（先行セッションの変更）

| ファイル | 内容 |
|---|---|
| `crates/stela-driver-gpu/src/i915.rs` | `handed()` を `!forced && (name == "HASWELL" \|\| anv::opens(device))` に変更。_HASWELL 60 ID を追加_。テストの ≥Gen9 範囲・デバイス数・除外リストを更新 |
| `crates/stela-driver-gpu/src/intel_stolen.rs` | Linux early quirk の `gen6` 方式（GMS bits 7:3、32 MiB 刻み、32-bit BSM）を追加。Haswell の 2 デバイスをテストに追加 |
| `crates/stela-loader/src/host_firmware/recipes/intel.rs` | `I915_PLATFORMS` の DMC を `Option` 化し、Haswell 60 ID を「DMC 不要」として追加 |
| `crates/stela-boot/src/engine/gpu/before.rs`, `before/intel.rs` | inventory が空でも `fallback: I915_TARGET` でファームウェア target を作り、VBT を束縛（`select_firmware` に第 5 引数を追加） |
| `crates/stela-driver-gpu/src/stack.rs`, `names/coverage.rs` | 期待デバイス数を Haswell 分だけ更新 |
| `crates/stela-gpu-maintenance/Cargo.toml` | workspace 継承の不整合を修正 |

## 2. lavapipe / ソフトウェア Metal スタック（先行セッションの変更）

| ファイル | 内容 |
|---|---|
| `third_party/llvm.sparse`, `third_party/mesa.sparse` | LLVM の CodeGen/ExecutionEngine/Target/X86 等を checkout に含める。Mesa の `src/gallium/targets/lavapipe/` 例外を追加 |
| `xtask/src/gpu/llvm.rs` | `AIR_LIBRARIES` を 12 → 45（`ExecutionEngine`, `MCJIT`, `RuntimeDyld`, `CodeGen`, `Target/X86`, `CGData` 等）、`UNITS`/`SKIPPED` を拡張。JIT スタブを追加 |
| `xtask/src/gpu/nvk.rs` | `Driver` に `opt_in` を追加し `STELA_VULKAN_SWRAST=1` で `swrast` ドライバ (`libvulkan_lvp.so`, `lvp_icdGetInstanceProcAddr`) をビルド。`-Dllvm=enabled -Dgallium-drivers=llvmpipe -Dcpp_rtti=true`、llvm-config を cross ファイルへ。`skipped` に HUD / `lp_bld_debug.cpp` を追加 |
| `xtask/src/gpu/sysroot.rs`, `radv/metal.rs` | Meson の LLVM 検出・共通フラグ調整 |
| `crates/stela-driver-gpu/build.rs` | `vulkan_drivers()` に `("swrast", "stela_vulkan_swrast")` を追加 |
| `crates/stela-driver-gpu/src/metal/vulkan.rs` | `DriverId::MesaLlvmPipe = 13` を追加 |
| `crates/stela-driver-gpu/src/metal/software.rs` **[新規]** | lavapipe の admission / Platform / DRIVER（PCI 一致ではなく driver id で選択） |
| `crates/stela-driver-gpu/src/metal/{native,device,open,backend}.rs` 等 | `software: bool` を追加、`DriverId::from_raw` が 13 を受理、`serves()` が software は driver id で一致 |
| `crates/stela-driver-gpu/src/compat/mesa/{lvp_nir_options.c,lp_disassemble.c}` **[新規]** | Mesa の stand-in |
| `crates/stela-driver-gpu/src/compat/libc/linux/udmabuf.h` **[新規]** | `VK_EXT_external_memory_dma_buf` 用 |
| `HASWELL_PORT.md`, `LAVAPIPE_FEASIBILITY.md` **[新規]** | 調査記録 |

---

## 3. 今回のセッションで追加した修正（時系列順）

### 3.1 LLVM の 2 段階 tablegen ブートストラップ — `xtask/src/gpu/llvm.rs`

完全な tblgen は `GenVT.inc` を自分で生成する前にそのヘッダを必要とするため、最初に最小 tblgen をビルドする。

```rust
const BOOTSTRAP_SOURCES: [&str; 4] = [
    "lib/Support", "lib/Demangle", "lib/TableGen", "utils/TableGen/Basic",
];
fn build_tool(..., bootstrap: bool, jobs: u16) -> Result<PathBuf> {
    let name = if bootstrap { "llvm-min-tblgen" } else { "llvm-tblgen" };
    let objects = directory.join(if bootstrap { "tool-min" } else { "tool" });
    // bootstrap: TOOL_MAIN のみ / full: llvm-tblgen.cpp を除く全 emitter
}
```
`build()` で `build_tool(bootstrap=true)` → `tablegen_headers()` → `build_tool(false)` → `tablegen_target(X86)` の順に呼ぶ。

### 3.2 LLVM の JIT 用実行可能メモリ — `xtask/src/gpu/compat/jit_memory.cpp` **[新規]**

`Support/Memory.cpp` を `SKIPPED` に入れ、代わりに `llvm::sys::Memory::{allocateMappedMemory,releaseMappedMemory,protectMappedMemory,InvalidateInstructionCache}` を実装。
`stela_libc_code_alloc(size)` / `code_release` / `code_protect` を呼ぶ（宣言は `host.h` を触らずこのファイル内に `extern "C"` で置く。触ると Mesa の C ユニットが全部再コンパイルされる）。

Rust 側: `crates/stela-boot/src/engine/gpu/code.rs` **[新規]**
- `page_window::code_leaf(physical)`（RWX）でページウィンドウに配置
- `BTreeMap<VA, Allocation { pages, _held: PinnedPages }>` で寿命管理
- `gpu.window.reserve/install_client/remove/release`、`Unmapped::Code`
- `code_protect` で `serialize_code()` の IRETQ を実行（x86 の命令ストリーム同期）

関連: `engine/gpu.rs` に `mod code;`, `Unmapped::Code`, レポート行の `{code}` 追加。`engine/host.rs` の `serialize_code()` を `pub(crate)` 化。

### 3.3 LLVM スタブの不足/重複解消 — `xtask/src/gpu/compat/jit_stubs.cpp`

- 重複を削除: `object::ObjectFile::createCOFFObjectFile`, `createMachOObjectFile`, `object::Archive::Child::getAsBinary`, `dwarf::CFIProgram::Instruction::getOperandAs{Unsigned,Signed}`（これらはアーカイブ内の実ユニットが定義している）
- 未定義 27 個を **llvm 名前空間で**定義（マングル名が `llvm::` 付きになるようにする）:
  `getCodeGenDataSectionName`, `CGDataOStream::patch`, `CodeGenData::getInstance`, `initializeAssignmentTrackingAnalysisPass`, `ModuleSymbolTable::CollectAsmSymbols`, `NewArchiveMember::NewArchiveMember`, `object::Binary::{getData,getFileName}`, `OutlinedHashTree::{insert,size}`, `OutlinedHashTreeRecord::serialize`, `StableFunctionMap::{insert,at,size,finalize}`, `StableFunctionMapRecord::serialize`, `sys::{getDefaultTargetTriple,getHostCPUName,getProcessTriple}`, `RuntimeDyld{COFF,MachO}::create`
- Mesa 側: `hud_graph_add_value`, `hud_pane_add_graph`, `hud_pane_set_max_value`, `lp_debug_dump_value`, `lp_bld_debug_info_type`, `lp_function_add_debug_info`

### 3.4 `std::setw` など — `xtask/src/gpu/compat/manipulators.h` **[新規]**

libc++ が `_LIBCPP_HAS_LOCALIZATION=0` で `setw/setfill/hex` を宣言しないため、`AddressSanitizer.cpp` にだけ `-include` で互換ヘッダを入れる（`llvm.rs` の per-unit flags）。共通ヘッダは変更しない。

### 3.5 毎回の Linux C 全再コンパイルを防止 — `xtask/src/gpu/nvk.rs`

```rust
// 旧: let _ = fs::remove_file(&linked);  ... fs::write(&linked, list)?;
let list = names.join("\n") + "\n";
if fs::read_to_string(&linked).ok().as_deref() != Some(list.as_str()) {
    fs::write(&linked, list)?;
}
```
`vulkan-drivers` は `stela-driver-gpu` の build.rs が監視しているため、同一内容の再書き込みで Linux C 2000+ ユニットが再ビルドされていた。

### 3.6 Haswell を「描画 GPU」として選択

- `crates/stela-driver-gpu/src/selection.rs` の `driven()`:
  ```rust
  draws: stack.draws() || crate::stack::software_for(u32::from(adapter.device)).is_some(),
  ```
  以前は `i915` の `draws()==false` なので `GPU SELECT ... not used` → GPU が 1 も起動しなかった。
- `crates/stela-boot/src/engine/gpu/gate.rs` の `open_gpu()`: `client::query()` を描画判定より前に移し、
  `metal_stack = software_for(chip).unwrap_or(bound.stack)` で `metal_stack.draws()` を判定。
  カーネル側は `bound.stack`（i915）のまま。

### 3.7 ACPICA continuation 問題

1. `engine/start.rs::take_laptop_features()`: ACPI ハードウェアモードが無いとき、
   `plan.battery/lid/brightness_keys` の `Choice::Taken` を `Skipped("no ACPI hardware mode")` に置き換える
2. `engine/aml.rs::retain_power()`: hardware 非 active では `lid.handle().notify()` を呼ばずログだけ出す
3. `engine/aml.rs`: グローバル `ACPI_HARDWARE: AtomicBool` を追加し、有効化時に立てる。
   `thread_id()` は `current_id()` が Err でも hardware 非 active なら合成 ID `1` を返す
   （名前空間読み取りだけのモードでは並行 AML が無いため。hardware active は従来どおり fatal）

### 3.8 翻訳器のアンダーフロー 3 箇所 — `crates/stela-compiler/src/x86_64/block.rs`

boot 14/15 で macOS カーネル翻訳中に fatal:

```rust
// region_joins は後方エッジ (to <= at) を含み得る。前方だけを join にする。
.filter(|&(at, to)| to > at)

let skipped: usize = joins.iter()
    .map(|&(at, to)| to.saturating_sub(at).saturating_sub(1)).sum();
let shortest = usize::from(self_loop.instructions).saturating_sub(skipped).max(1);
// 別箇所の u8 変換も saturating_sub 経由に変更
```

### 3.9 インストール後の PPS タイムアウト回避 — Linux patch series

インストール後の再起動で、Haswell パネルが `PP_ON` のまま `PP_READY` が立たない状態になり、
i915 の `wait_panel_status()` が 5 秒 timeout → teardown の WARN 連鎖 → `probe failed: -12`
（GPU が 1 も起動しない）になっていた。

新規パッチ `third_party/patches/linux/0235-a-haswell-panel-left-on.patch` は
`intel_pps.c::wait_panel_status()` 本体を修正する（`wait_panel_off()` の待ちだけを
スキップする初期案は boot 23 で PPS timeout が再発したため不採用）。**eDP は登録したまま**
にするのが肝（最初に eDP を丸ごとスキップしたところ、CRTC の dotclock=0 で probe が
別の -ENOMEM になった）:

```c
static void wait_panel_status(struct intel_dp *intel_dp,
			      u32 mask, u32 value)
{
	...
	pp_stat_reg = _pp_stat_reg(intel_dp);
	pp_ctrl_reg = _pp_ctrl_reg(intel_dp);

#ifdef CONFIG_STELA
	/* PP_CONTROL の書き込みで既に off を要求済み。PP_READY が立たない
	 * sequencer は off を報告できないので、待たずに完了とみなす。 */
	if (!(intel_de_read(display, pp_stat_reg) & PP_READY))
		return;
#endif

	drm_dbg_kms(display->drm, ...);	/* 元の待ちループはそのまま */
	...
}
```
パッチ series が変わるため `cargo xtask gpu fetch` で checkout を作り直し、
Linux C を再コンパイル（約 60 分）が必要。

### 3.10 GPU ロック統計のオーバーフロー — `engine/gpu/gate.rs`

`bool::then_some` は条件が false でも引数を評価するため `key - 1` が `key == 0` でアンダーフロー:

```rust
(key != 0 && (held | waited | compiled) != 0).then(|| (key - 1, held, waited, ...))
```

---

## 4. ビルド環境（このマシン固有）

- Rust 1.99.1 を `~/.cargo` に rustup で再導入（`--target x86_64-unknown-uefi` 等）
- Clang はシステムの `/usr/bin/clang-22` を使用（`LIBCLANG_PATH=/usr/lib/x86_64-linux-gnu/libclang-22.so.22`）
- `.tools/gpu/generators` の venv が壊れていたため再作成:
  ```sh
  python3 -m pip --version >/dev/null   # 必須: ホストの pip（venv はこれを使う）
  python3 -m venv --system-site-packages --without-pip .tools/gpu/generators
  .tools/gpu/generators/bin/python3 -m pip install meson==1.11.2 ninja==1.13.2 \
      pkgconf==2.5.1.post2 Mako==1.4.3 packaging==26.3 PyYAML==6.0.3
  printf 'meson==...\n' > .tools/gpu/generators/stela-pins   # xtask の stamp
  ```
- `apt-get download bison flex m4` → `dpkg-deb -x` で `/tmp/opencode/tools-root` に展開し、
  `.tools/gpu/generators/bin/` へ symlink。`BISON_PKGDATADIR=/tmp/opencode/tools-root/usr/share/bison`,
  `M4=/tmp/opencode/tools-root/usr/bin/m4` を環境に設定。

### ビルドコマンド（デバッグ EFI）

この文書の分割PR（#129 パッチ列 / #130 ドライバ＋boot / #131 本PR）を
**3つとも merge した完全なツリー**で作業すること。単体の分割ブランチでは
`STELA_VULKAN_SWRAST` の選択先（Metal の software デバイス）も `intel_hasvk`
のリンクも入らず、実用イメージにならない。

```sh
cd stambha
CLANG=/usr/bin/clang-22 STELA_VULKAN_SWRAST=1 \
BISON_PKGDATADIR=/tmp/opencode/tools-root/usr/share/bison \
M4=/tmp/opencode/tools-root/usr/bin/m4 \
cargo xtask boot build
```

### リリース EFI（`STELA_RELEASE` を設定すると Intel ポートが外れる）

`STELA_RELEASE` を設定したビルドでは `linked_features` が Intel ポートを外す。
Intel ポートを残すには `STELA_RELEASE` を未設定のままにする。`cargo xtask dist` でも
同じ選択になるため、以下は同等の直接ビルド手順（代替）である。

`stela-mesa` の `build.rs` は事前にビルド済みの GPU アーカイブを要求するため、
クリーンツリーでこのコマンドを直接実行すると失敗する。先に上の
`cargo xtask boot build`（内部で fetch する。または `cargo xtask gpu fetch` の後に
`STELA_VULKAN_SWRAST=1 cargo xtask gpu nvk`）でアーカイブを作っておくこと。

```sh
cargo build --locked --manifest-path crates/stela-boot/Cargo.toml \
  --target x86_64-unknown-uefi --target-dir target/boot --release \
  --features nvk,amdgpu,intel
```

---

## 5. USB の EFI 差し替え手順

EFI パーティション (`/dev/sdb1`, 200 MiB) は `udisksctl mount -b /dev/sdb1` でユーザー権限でマウントできる。

- **必要空き容量**: 差し替えが ESP 上に置くのは新しい `.new` だけ（旧ローダーは
  STELA 側に退避する）ので、必要な空きは「新イメージ + 余裕」程度。`df -k "$EFI"`
  で確認し、足りなければリリースイメージ（約 85 MB）を使うか、より大きい ESP を
  用意する（debug イメージは約 110 MB）。ESP 全体の容量とは別の、追加で必要な
  空きの話であることに注意。`cp` が途中で失敗しても既存の `BOOTX64.EFI` はそのまま
  残る（`.new` を消して再試行する）。

```sh
set -e
# 直前にビルドした profile を指定する（debug ビルドなら debug、
# リリースビルドなら release）。ビルドと差し替えで同じ値を使うこと。
PROFILE=debug
OBJ=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-objcopy
$OBJ --strip-debug "target/boot/x86_64-unknown-uefi/$PROFILE/stela.efi" /tmp/new.efi
test -s /tmp/new.efi
EFI=/run/media/dino/EFI/EFI/BOOT
# .new を置ける空きがあるか（上記の必要量）。
df -k "$EFI"
# Stage beside the loader first: the rename within the same filesystem is
# atomic, so a failed copy never leaves the stick without a bootloader.
cp /tmp/new.efi "$EFI/BOOTX64.EFI.new"
test -s "$EFI/BOOTX64.EFI.new"
# The backup lives on the STELA data volume; mount it first (sdb2 here).
STELA=/run/media/$USER/STELA
udisksctl mount -b /dev/sdb2 || true   # already mounted is fine
# 差し替えごとに別名の退避にする（既存を上書きしない）。
backup="$STELA/stela/BOOTX64.EFI.prev$(date +%Y%m%d-%H%M%S)"
test ! -e "$backup"
cp "$EFI/BOOTX64.EFI" "$backup"
mv "$EFI/BOOTX64.EFI.new" "$EFI/BOOTX64.EFI"
# setup.json の stela_version を sha256 の先頭 16 hex に更新し、
# stela_release もビルドのバージョン（例: 0.6.5）に更新（JSON 妥当性を確認）
```
退避済み: `BOOTX64.EFI.stela-backup`（0.6.1 オリジナル）, `.prev`〜`.prev6`。
`setup.json.bak`〜`.bak7` も退避済み。

`stela_release` を更新しないと、CLI はこのスティックを古いリリース（`Older`）と
判定する。`stela_version` と `stela_release` は必ず同じ差し替えで更新すること。

---

## 6. boot.log の解析方法

`EFI/stela/boot.log` は独自バイナリ形式（`STELALOG` magic, version 2, 8 MiB リング）。
`stambha log` が形式を解いてリングの巻き戻しも扱う（現行のブートは `STAMBHA BOOT n`
マーカー、0.6.1 以前は `STELA BOOT n`）:

```sh
# 先に ./resume-haswell-build.sh（または cargo xtask dist）で CLI を作る。
# `log` は -o の出力ファイルを上書きする（ドライランなし）。消してよいパスを指定する。
./target/release/stambha log /run/media/dino/EFI/EFI/stela/boot.log -o /tmp/boot.txt -y
grep -nE '^=== (STAMBHA|STELA) BOOT ' /tmp/boot.txt | tail -3   # 最新ブートの区間（0.6.1 以前は STELA）
```

FATAL は `STAMBHA FATAL`、停止は `STAMBHA STOPPED code=0x..`、再起動は
`STAMBHA RESTART` で検索できる（0.6.1 以前は `STELA FATAL` / `STELA STOPPED`）。
リングの末尾と先頭には古いブートの断片が回り込むので、`BOOT` マーカーの区間で切る。

---

## 7. boot 履歴と修正の対応

| boot | 失敗内容 | 対応 |
|---|---|---|
| 7 | 旧 0.6.1: `no GPU started` | software stack の配線 |
| 8 | `ACPICA called outside owned continuation` (laptop-auto) | 3.7-1 |
| 9 | 同じく SMBus 起動時 | 3.7-2 |
| 10 | 同じく `AcpiOsGetThreadId` | 3.7-3 |
| 11 | fatal なし。インストーラの `mount_apfs` で 5 分停止 → 内蔵 SSD 消去後に再試行 | （ディスク側の不整合） |
| 14 | `block.rs:1555` subtract overflow | 3.8 |
| 15 | `block.rs:1563` subtract overflow | 3.8 |
| 16 | `gate.rs:1153` subtract overflow | 3.9 |
| 17 | 約 500 秒でインストーラ到達。約 680 秒で guest が `waitq lock timeout` panic → `stale usbmux stream` | リリース最適化 EFI をビルド |
| 18 | デバッグ EFI で約 3062 秒まで進むが、`installer: fdr recover` で guest が `Ticket spinlock ... timeout (waiting for 0x2b, owner on CPU 0)` panic → `stale usbmux stream` | **リリース EFI（70 MB, `704cfb10276f8509`）に差し替え済み** |
| 19-20 | インストール成功。再起動時に PPS タイムアウト | 下記 3.10 |
| 21 | 再起動後 GPU Start で停止: `i915 ... PPS 0 panel status timeout: PP_STATUS 0x80000008 PP_CONTROL 0x00000007` → `probe failed: -12` | `third_party/patches/linux/0235-a-haswell-panel-left-on.patch` を追加し、リリース EFI（`64ccb3786237eb3d`）に差し替え済み |
| 22 | eDP スキップ版で `crtc 53: Can't calculate constants, dotclock = 0!` → 別の `probe failed: -12` | パッチを「eDP は登録したまま `wait_panel_off()` の待ちだけスキップ」に書き換え |
| 23 | `wait_panel_off()` だけの回避では不足以、PPS timeout が再発（`PP_STATUS 0x80000008`）→ `probe failed: -12` | パッチを `wait_panel_status()` 本体に移し、**PP_READY が立たないなら全 PPS 待ちをスキップ**する方式に変更 |
| 24 | PPS 待ちは消えたが、probe は別の `-ENOMEM`（GEM/display init）で失敗。WARN は teardown のもの | `i915.disable_display=1` を Rust 側コマンドラインに追加（Rust のみの再ビルド 12 分） |
| 25 | `i915.disable_display=1` は渡ったが connector は残り、同じ `-ENOMEM` | C を再び変更せず診断方法を検討 |
| 26 | 診断結果 `STELA: intel_gt_init failed: -12`（`kernel_vm` は成功） | `0235-debug-i915-init.patch` を細分化（scratch / engines / uc / resume / defaults に `drm_err`） |
| 27 | 診断確定: `STELA: __engines_record_defaults failed: -12` | `0235-debug-i915-init.patch` に CONFIG_STELA の early return を追加（default_state=NULL は各 submission backend が処理） |
| 28 | i915 は bind 成功（`i915 bound it`）したが `GPU USE draws macOS: none` で停止 | `metal_choice()` が `bound.stack.draws()` しか見ていなかったため、`software_for(device)` も見るように修正 |
| 29 | i915 bind 成功後、Metal デバイス開始時に page fault (`vector=14, cr2=0x19f7da068`, RIP = LLVM `GenericDINode::getImpl` 付近, stack に `gallivm_verify_function`) | `code.rs` の `stela_libc_code_protect()` から `serialize_code()` の IRETQ を外す（Rust のみ） |
| 30 | IRETQ 同期を外したリリース EFI（`81426d557d3ad41d`, 70 MB）に差し替え。同じ page fault | release 最適化依存の疑いで debug ビルドへ |
| 31 | 全修正入り debug EFI（`0978206f2c1bc83c`, 110 MB）に差し替え | 検証待ち |

## 8. 残課題

- boot 17/18 の guest panic (`AppleSMC kPanicBegin MBSE failed`, `waitq lock timeout` /
  `Ticket spinlock timeout`, cpu 2 が CPU 0 を待つ) は Stela のコードではなく macOS ゲスト側。
  デバッグビルドの遅さが原因の可能性が高いため、**リリース最適化 EFI に差し替え済み**
  （`704cfb10276f8509`, 70 MB, `BOOTX64.EFI.debug-final` に旧 EFI を退避）。
  リリースビルドは 61 分 48 秒（Linux C の再コンパイルを含む）
- Wi-Fi `8086:08b1` と HD Audio は引き続き非対応（fatal ではない）
- 実機でのインストールは完了している（19-20）。残るのはディスプレイ／デスクトップ表示の検証で、
  インストーラの成否ではない

## 9. 別 AI が同じ編集をするときのチェックリスト

1. `haswell-port` ブランチ / commit `15e62270a` を基点にする
2. 上記 1〜3 のファイルを同じ内容に変更（新規ファイルはそのまま作成）
3. `host.h` / `libc.c` は**変更しない**（Mesa C のフル再ビルドを誘発するため）
4. `Support/Memory.cpp` は `SKIPPED` に入れ、`jit_memory.cpp` を追加すること
5. `jit_stubs.cpp` の新しい定義は必ず `namespace llvm` 内に置く（マングル名）
6. 環境変数 `CLANG`, `STELA_VULKAN_SWRAST`, `BISON_PKGDATADIR`, `M4` を固定する
7. 差分ビルドなら `cargo xtask boot build` は 2〜3 分、Linux C を作り直すと 30〜45 分
8. EFI は strip して 200 MiB の ESP に収める（release は 70 MB）
9. **大きな再コンパイルの回避（重要な訂正）**: `stela-c-build` の C アーカイブは
   `cc::Build::compile()` を使い、**build script が 1 回でも走ると 2208 個すべてを
   再コンパイルする**。LLVM 側の `stale()` のような単位別キャッシュは無い。
   したがって mtime を戻して「1 ユニットだけ古くする」工夫は効かない
   （実際に試したが 328 個/5 分のペースで全再ビルドが走った）。
   **唯一の回避策は「build script を再実行させない」こと**で、具体的には
   patch series（`third_party/patches/linux/*`）と Linux ソースの両方を変更しないこと。
   C の変更が避けられないなら、60 分の再ビルドを織り込んで作業すること。
   逆に Rust のみの変更なら `cargo xtask gpu fetch` を通さず直接 `cargo build` すれば
   C は再ビルドされない。
