# lavapipe を Stela の Metal バックエンドにする実現可能性

目的: Intel HD 4400 (Haswell) で hasvk の機能不足を代替する代わりに、Mesa のソフトウェア Vulkan ドライバ **lavapipe (lvp)** に Metal デバイスを担わせる。カーネル側 i915 は表示（scanout）のみに使う。

## 確認できた事実

### lavapipe 側（pin 済み Mesa 26.2.5 のソース）

- ソースは checkout に存在する: `third_party/mesa/src/gallium/frontends/lavapipe/`。`third_party/mesa.sparse` は lavapipe を除外していない。
- Meson では `-Dvulkan-drivers=swrast` で有効化され、`with_swrast_vk` のとき `src/gallium/meson.build:255-256` が `frontends/lavapipe` と `targets/lavapipe` を追加する。静的ライブラリは `liblavapipe_st.a`、ICD ターゲットは `libvulkan_lvp.so`（`frontends/lavapipe/meson.build:69-76`）。
- **Stela の必須18機能をほぼ満たす**（`lvp_device.c:416-578` の feature 初期化）:
  - `bufferDeviceAddress = true` (:531)
  - `descriptorIndexing`, `runtimeDescriptorArray`, `descriptorBindingPartiallyBound`, `descriptorBinding*UpdateAfterBind` (:501-521)
  - `shaderSampledImageArrayNonUniformIndexing`, `shaderStorageImageArrayNonUniformIndexing` (:506-508)
  - `shaderFloat16` (:498, LLVM の fp16 サポート依存)
  - `dynamicRendering` (:554), `maintenance4` (:556), `maintenance5` (:574), `dynamicRenderingLocalRead` (:573)
  - `timelineSemaphore` (:530), `synchronization2` (:551), `vulkanMemoryModel` (:534), `hostQueryReset` (:529)
  - `VK_EXT_dynamic_rendering_unused_attachments = true` (:236)
  - `VK_KHR_external_memory_fd = true` (:155)
  - キュー族の `timestampValidBits = 64` (:1755) で、`NativeBackend::select` の要件も満たす。
- `VK_EXT_external_memory_dma_buf` は条件付き: `HAVE_LIBDRM` と linux/udmabuf.h が必要で、`pscreen->caps.dmabuf` に import/export ビットが立つときのみ (`lvp_device.c:1517-1535`)。

### Stela 側の統合ポイント

1. **ドライバ ID**: `crates/stela-driver-gpu/src/metal/vulkan.rs:212-220` の `DriverId` は RADV/Intel/Venus/NVK のみ。`VK_DRIVER_ID_MESA_LLVMPIPE = 13`（Mesa の vulkan_core.h:6353）を追加し、`native/physical.rs:487` の `DriverId::from_raw` が受理するようにする。
2. **物理デバイスの選択**: `native.rs:1162-1251` の `select()` は `snapshot.identity.pci_bus == Some(pci)` を要求する。lavapipe は実 PCI を持たないため、「ソフトウェアドライバは任意の GPU に割り当ててよい」という規則（例: `driver_id == MesaLlvmPipe` のとき PCI 一致を要求しない）が必要。
3. **NIR オプション**: `metal/open.rs:1231-1237` と `metal/nvidia.rs:126` 等が、各ドライバの `nir_shader_compiler_options` を C の shim 経由で取得する。lavapipe は gallium の `pscreen->nir_options[]` を `lvp_device.c:1507` で `device->drv_options[]` にコピーしているので、`compat/mesa/` に同等の shim を追加して `Driver.nir_options` を出せるようにする（`anv_nir_options.c` / `radv_nir_options.c` が前例）。
4. **ビルド**:
   - `third_party/mesa.sparse:57` が `/src/gallium/targets/` を除外しているため、`targets/lavapipe/` とその `meson.build` を例外として含める必要がある。
   - `xtask/src/gpu/nvk.rs` の `Driver`（`:66-94`）と `DRIVERS`（`:238`）に `swrast` を追加し、`-Dvulkan-drivers=...` に `swrast` を渡す（`:499`）。`whole` に `liblavapipe_st` と swrast/llvmpipe のアーカイブを入れる必要がある。
   - `crates/stela-mesa/src/lib.rs` に lavapipe の ICD エントリを extern 宣言し、`crates/stela-driver-gpu/build.rs:46` の `vulkan_drivers()` が新しい cfg を認識するようにする。
5. **スタックの構成**: 現在 `GpuStack` は「1 ベンダ = 1 カーネルドライバ + 1 Vulkan ドライバ」で、`metal_devices()` は描画 GPU を選ぶ。software デバイスは実 PCI を持たないので、`i915` を表示専用にしつつ lavapipe を描画担当にする新しいスタック/選択規則が必要（例: `GpuStack::select` に「ソフトウェアスタック」を追加し、表示ドライバとは別に Metal デバイスを開く）。
6. **メモリ輸入**: `metal/open.rs` の `Exporter` はゲスト RAM を dma-buf fd として渡し、`unmet()` は `limits.dma_buf_import` を要求する（`vulkan/backend.rs:544`）。lavapipe が `HAVE_LIBDRM` なしでビルドされるか、Stela の freestanding 環境で `drmPrimeFDToHandle` 相当が動かない場合はここが詰まる。その場合は lavapipe 自身のホストメモリにコピーする経路（`-Dvulkan-drivers=swrast` + `PIPE_MEMORY_FD` の確認、または Exporter の代替実装）が必要。

## 判断

- **機能要件の観点では有望**: hasvk で欠けていた8項目は lavapipe ではほぼ揃っており、「代替機能を自作する」より遥かに現実的。
- **統合の観点では中〜大規模**: 上記 1〜6 の配線が必要で、特に 2（PCI 一致規則）、5（表示と描画の分離）、6（dma-buf）が設計変更を伴う。コード量は数千行規模・工数は 2〜4 週間（実機調整除く）と見積もる。
- **性能**: i5-4200U（2コア/8.5GB）での CPU ラスタライズは 1366x768 でも非常に遅いと予想される。インストール時の復旧やテキスト中心の操作ならともかく、通常のデスクトップ利用には実用的でない可能性が高い。
- **実機検証は必須**: ソフトデバイスの選択、VBT からのパネル認識、Metal サービスの起動、WindowServer の到達は、この環境からは確認できない。

## このセッションで着手した項目（プロトタイプ）

- ✅ `DriverId::MesaLlvmPipe = 13` を追加（`metal/vulkan.rs`）。
- ✅ `Loader` / `Driver` に `software: bool` を追加し、既存の NVK/ANV/RADV は `false`。
- ✅ `NativeBackend::serves()`（純粋関数）で、ソフトドライバは driver id、ハードウェアドライバは PCI で一致させる規則を実装し、ホストテストを追加（`metal/native/tests.rs`）。
- ✅ NIR options shim の骨格 `compat/mesa/lvp_nir_options.c` を追加。
- ✅ `third_party/mesa.sparse` に `targets/lavapipe/` の例外を追加。
- ✅ 検証: `cargo test -p stela-driver-gpu --lib --features metal-vulkan` → **847 passed, 0 failed**、`--features i915-port,xe-port,metal-vulkan` → **888 passed, 0 failed**（`serves()` と Haswell のテストを含む）。
- ✅ `xtask` の `Emulations` 引き数を修正し、`cargo check -p xtask` 成功。
- ✅ `xtask/src/gpu/nvk.rs` に `Driver::opt_in` を追加し、`STELA_VULKAN_SWRAST=1` のときだけ lavapipe をビルドする機構を用意。`swrast` ドライバ定義（`libvulkan_lvp.so`, `lvp_icdGetInstanceProcAddr`, `whole: liblavapipe_st` 等）を追加。
- ✅ `third_party/mesa.sparse` から `src/gallium/targets/` の除外を外し、lavapipe の ICD ターゲットが checkout されるようにした（fetch 成功を確認）。
- ✅ `crates/stela-driver-gpu/src/metal/software.rs` に software stack の骨格（lavapipe の admission と Driver）を追加。`RUSTFLAGS='--cfg stela_vulkan_swrast' cargo check -p stela-driver-gpu --features metal-vulkan` 成功。
- ✅ **`STELA_VULKAN_SWRAST=1 cargo xtask gpu nvk` 成功**: `881 objects of Vulkan drivers nouveau, swrast in libstela-nvk.a`。`vulkan-drivers` 記録も `nouveau, swrast`。
  - 必要だった調整: `-Dllvm=enabled`、`-Dgallium-drivers=llvmpipe`、`-Dcpp_rtti=true`、pkgconf 用 `/tmp` symlink、cross ファイルへの `llvm-config`（共有 libLLVM を持つシステム版）、bison/flex のユーザー領域導入、`BISON_PKGDATADIR`、HUD と lp_bld_debug の Unit 除外、`objects` を lavapipe frontend に変更。
  - `linux/udmabuf.h` を compat libc に追加し、`HAVE_LINUX_UDMABUF_H` と `HAVE_LIBDRM` の両方を確認。したがって lavapipe は `VK_EXT_external_memory_dma_buf` を報告し、`unmet()` の dma-buf 要件を満たす。
- ✅ boot 側の配線: `stack::software_for(chip)` が Haswell に `SOFTWARE` stack（lavapipe を Vulkan、i915 を表示に使う）を返し、`gate.rs` の `Gpu` に使う。この変更はオプトインで、通常ビルドでは `None`。
- ✅ `RUSTFLAGS='--cfg stela_vulkan_swrast' cargo check -p stela-driver-gpu --features metal-vulkan,i915-port` 成功（exit 0）。
- ❌ **`cargo xtask boot build` は最終リンクで失敗**: lavapipe/llvmpipe の `lp_bld_misc.cpp` が `llvm::EngineBuilder`, `llvm::MCJIT`, `llvm::RuntimeDyld`, `llvm::SectionMemoryManager`, `llvm::LegacyJITSymbolResolver` 等を要求するが、Stela の `libstela-llvm.a` は AIR コンパイラ用の最小構成（AIR_LIBRARIES 12個 + UNITS 12個）で、JIT/ExecutionEngine を含まない。`xtask/src/gpu/llvm.rs` の `AIR_LIBRARIES` に `ExecutionEngine`, `MCJIT`, `RuntimeDyld`, `Object`, `Target/X86` 等を追加し、さらに UEFI 上で動的コード領域（RWX）とシンボル解決を実装する必要がある。**この原型はここで閉塞**。オプトインのみなので既定ビルドへの影響はなし。
- 実機（Toshiba）での検証はこの環境からは不可。
- ⏳ Mesa の `-Dvulkan-drivers=...,swrast` ビルド、`Driver`/`GpuStack` への software stack 登録、`stela-mesa` の extern、dma-buf 経路の確認は未実施。

## 推奨する進め方

1. 静的な準備: `DriverId::MesaLlvmPipe` 追加、sparse の lavapipe target 例外、NIR shim の骨格、`Driver`/`GpuStack` の「software stack」エントリ。
2. Mesa を `-Dvulkan-drivers=...,swrast` でビルドし、`libvulkan_lvp.so` がリンクできることを確認（要 clang/frsl 環境）。
3. `NativeBackend::new` に「software device は pci を問わない」規則を入れ、`Device::new` まで到達するホストテストを書く。
4. dma-buf の可否を Stela の Linux/DRM shim で確認。不可なら Exporter の代替を設計。
5. 実機（Toshiba）で i915 表示 + lavapipe 描画の組み合わせを試験。

## 参考

- 上の hasvk の機能ギャップ表は `HASWELL_PORT.md` を参照。
- Hackintosh の HD 4400 は OpenCore + WhateverGreen の fake ID (HD4600) と framebuffer パッチで Monterey 12 まで動くが、これは x86 macOS と Apple の Intel kext の話であり、arm64 macOS 27 + Apple GPU を要求する Stela には転用できない。
