# Haswell ポート作業ノート — Intel HD Graphics 4400 (8086:0a16)

## 対象

- log.txt の PC: Toshiba ノート / Intel Core i5-4200U / **Intel HD Graphics 4400 (Haswell, Gen7.5, 8086:0a16 rev 09)** / 8.5 GB RAM / 1366x768 / 内蔵 Wi-Fi 8086:08b1 / 有線なし。
- 作業ブランチ: `haswell-port`（`origin/gpu-experimental` の commit `15e62270a` を基点）。

## 確認済みのブロッカー（コード参照付き）

1. **カーネル側**: `crates/stela-driver-gpu/src/i915.rs` の `handed()` は ANV が開くデバイスのみを i915 に渡す。ANV は `crates/stela-driver-gpu/src/anv.rs:39` で `VERSIONS = 9..=30`（Gen9〜Xe3）に限定されており、Haswell (Gen7.5) は対象外。Mesa は Gen7/8 を `hasvk` に委譲しており、Stela のビルドは ANV のみをリンクする。
2. **Metal デバイス**: `crates/stela-boot/src/engine/start.rs:157-163` が、Metal デバイスを開けない通常起動を `STELA FATAL` で停止させる（log.txt 末尾と一致）。
3. **ソフト合成の退避路は限定的**: `crates/stela-boot-core/src/options.rs:571-594` によれば AGX を隠してソフトコンポジタを使えるのは recoveryOS / シングルユーザー / repair boot のみで、通常の macOS デスクトップは GPU を必要とする。
4. **その他の実機側問題**: Wi-Fi 8086:08b1 は非対応、有線アダプタなし、`--acpi-hardware` 未指定でバッテリー/蓋/輝度キーがオフ、log には Data ボリューム mount error 66 → fsck panic も記録されている。

##  ports の構成（現状）

- `xe-port`: xe (Gen9 以降) + ANV。Haswell は xe のテーブルにない（`crates/stela-driver-gpu/src/xe.rs:27-35`）。
- `i915-port`: i915 (Skylake〜Ice Lake = Gen9〜11) + ANV。Haswell は `i915.rs` のテーブル/`anv::opens()` の両方で除外。
- シェーダ側には `crates/stela-driver-gpu/src/intel/dispatch/gen75.c`（Gen7.5）と gen7 用の制約テストが存在する。

## 重要：カーネル側は既に Haswell を持っている（調査結果）

- `third_party/linux` は **Linux 7.2.12**。`include/drm/intel/pciids.h:222-232` に `INTEL_HSW_GT2_IDS`（`0x0a16` と `0x0416`）、`drivers/gpu/drm/i915/i915_pci.c:386-408` に `G75_FEATURES` / `HSW_PLATFORM` / `hsw_gt2_info`、`:822` で登録済み。
- つまり「Linux に Haswell ドライバが無い」のが原因ではない。塞いでいるのは `crates/stela-driver-gpu/src/i915.rs:53-62` の `admits()` が `anv::opens()` を要求し、`anv.rs:58-66` が Haswell を hasvk に回すこと。
- Stela の Linux 設定は `CONFIG_ACPI` / `CONFIG_INPUT` を外しており（`crates/stela-linux/src/compat/generated/autoconf.h:146-148`）、独自 ACPICA は namespace のみ。`--acpi-hardware` を指定すると（`--no-acpi-hardware` が優先しない限り）hardware mode が有効になり、`HostAcpi` は `FULL_CAPABILITIES` を選ぶ。有効化は条件付きで、ファームウェア/EC の実装によっては失敗し得る。
- Haswell に効き得る既存パッチ: `0229`（GTT mmap）、`0231`/`0232`（drm cache writeback）、`0233`（i915 パネル PWM バックライト）。Haswell 専用パッチはなし。

## ブート／実機側の追加事実（調査結果）

- `--acpi-hardware` は存在し、`--no-acpi-hardware` が優先しない限り hardware mode を有効にする（`aml.rs` の capabilities は固定 0 ではない）。有効化は条件付きで、ファームウェア/EC の実装によっては初期化に失敗し得る。`--laptop auto` が battery/lid/brightness/trackpad を付与する。代替は `--test-battery PERCENT,STATE`。
- Wi-Fi 8086:08b1 は `crates/stela-driver-net/src/wifi/unsupported.rs:17-19` で明示的に非対応。対応カード（Intel AX2xx / MT7925 / RTL8822CE / RTL8852CE）または USB Ethernet + `--guest-network` が必要。
- キーボードは `--input` を明示すれば i8042 が使える見込み。非 precision タッチパッドは非対応。
- log の Data ボリューム error 66 は「初期 mount」ではなく repair のオプション step 8 の **read-only 再マウント** (`mount -u -r /System/Volumes/Data`) の失敗。step 8 は `required: false` で続行され、`reboot -q` 後に fsck boot task が kill されて panic したが、因果は推測（未証明）。再インストール / `stambha repair` / step 8 と reboot 手順の修正が選択肢。
- 通常起動の GPU fatal は `start.rs:155-163`。`--single-user` / `--bundle-repair` は迂回する。
- 検証には `nvk,amdgpu,intel` feature の非リリース image が必要（リリースは Intel port を外す: `xtask/src/boot.rs:537-539`）。

## 決定的な制約：hasvk を繋いでも Metal デバイスが開けない（調査結果）

Mesa 26.2.5 の hasvk（`third_party/mesa/src/intel/vulkan_hasvk/`）は checkout に存在するが、Gen7.5 で Stela の Metal デバイス要件（`crates/stela-driver-gpu/src/metal/vulkan/backend.rs:572-624`）のうち少なくとも 8 項目を false で報告する:

| 要件 | hasvk Gen7.5 | 根拠 |
|---|---|---|
| `bufferDeviceAddress` | false | `anv_device.c:452`（`ver >= 8 && use_softpin`、`:1782`） |
| `shaderFloat16` | false | `anv_device.c:419`（`ver >= 8`） |
| `descriptorIndexing` / `runtimeDescriptorArray` | false | `:422`, `:442` |
| `descriptorBindingPartiallyBound` | false | `:440` |
| `descriptorBindingUpdateAfterBind` | false | `:434-439` |
| `shaderImageArrayNonUniformIndexing` | false | `:427`, `:429` |
| `storageImageWithoutFormat` | false | `:381` |
| `dynamicRenderingUnusedAttachments` | 未実装 | ANV の `:933` に対し hasvk に代入なし |

さらに FP32 denorm preserve も HW/コンパイラ双方で不可（`hosted/fp_controls.h:23-31`、`hasvk anv_device.c:791`）。WindowServer は Apple3 を要するが、hasvk は `shader_storage_image_multisample` と `dynamic_rendering_local_read` も満たせない（`capabilities.rs:831-842`）。

ANV 単体での Gen7.5 拡張も Mesa の明示的なガード（`src/intel/vulkan/anv_physical_device.c:2857,2862-2866`）とビルド分離（ANV=BRW / hasvk=ELK）により設定変更では不可能。**hasvk を配線するだけでは `Device::new` の要件チェックで拒否され、デスクトップには到達しない。** 到達には Mesa の機能実装（数週間〜、HW 機能不足で不可の可能性）か Metal ABI 側の広範な緩和が必要。

## 実施したカーネル側パッチ（このセッション）

- `crates/stela-driver-gpu/src/i915.rs`: Haswell (Gen7.5) を `handed()` に追加（`HASWELL` プラットフォーム、ANV の下限は変更せず）。テストの ≥Gen9 範囲・デバイス数・除外リストを更新。
- `crates/stela-driver-gpu/src/intel_stolen.rs`: Linux early quirks の `gen6` 方式（GMS bits 7:3、32 MiB 刻み、32-bit BSM）を追加。Haswell の 2 デバイスをテストに追加。
- `crates/stela-loader/src/host_firmware/recipes/intel.rs`: `I915_PLATFORMS` の DMC を `Option` 化し、Haswell 60 ID を「DMC 不要」プラットフォームとして追加。
- `crates/stela-boot/src/engine/gpu/before.rs` / `before/intel.rs`: 空 inventory のとき GPU ファームウェアの target を `I915_TARGET` から取れるようにし、VBT をその target に束縛。
- `crates/stela-driver-gpu/src/stack.rs`, `names/coverage.rs`: 期待デバイス数を更新。
- `crates/stela-gpu-maintenance/Cargo.toml`: workspace 継承の不整合を修正（テスト実行に必要）。

## 検証状況

- `cargo test -p stela-driver-gpu --lib`（既定 feature）: 68 tests passed.
- `i915-port` feature 付きのテストは `cargo xtask gpu fetch`（Stela パッチ適用）後に再実行予定。
- 実機（Toshiba）での検証はこの環境からは不可。下記「実機テスト」の手順を参照。

## 残作業（ Gecko デスクトップ到達のため）

1. hasvk のビルド・リンク（Mesa `-Dintel-elk=true`、ANV とのシンボル衝突回避、ELK 用 NIR options）。
2. Metal admission で chip の版本により ANV / hasvk を選択（driver ID は両者とも 6 で区別不可）。
3. **18 要件中 8 項目の機能ギャップ**の解消（Mesa 側実装または Metal ABI の緩和）。ここが最大の障壁で、Haswell の HW 機能不足なら不可。
4. FP32 denorm preserve の無効化（セマンティクス低下）と Apple3 要件の妥協点の決定。
5. 実機で `--input`、`--display-size 1366x768`、Wi-Fi/有線カード、repair/fsck の切り分け。
6. 対照実験: 同じ Toshiba で Linux 7.2.12 を起動し、i915 が 0a16 を bind することを確認。

## この環境の準備状況

- Rust 1.99.1 をユーザー領域に導入済み（rustup、`.cargo/bin`）。
- LLVM 22.1.8 の公式プリビルドを `~/.local/tools/LLVM-22.1.8-Linux-X64/` に展開済み（SHA256 検証済み）。clang-22 を `CLANG` に指定して使用。
- `third_party/` の submodule 取得済み。`cargo xtask gpu fetch` で Stela パッチを適用中。
- sudo はパスワード required（システム変更不可だが、ユーザー領域のツールで対応可）。
