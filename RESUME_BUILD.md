# Haswellビルド再開メモ

## 次回の進め方（区切り時点のロードマップ）

前提: USB は安定版 `6f9fbb0c`（CPU合成・カーソル表示）。コードは
`haswell-wip`（PR #113 は凍結）。`SUMMARY.md` に外部向け要約あり。

### Phase 1: ハングしない読み出し経路の確立（最優先・enabler）
- 現状 `copy_texture_to_buffer` を DISPLAY_QUEUE で発行 → ハング/パニック。
- 既存の **`Device::read_back` / `synchronize_texture`**（managed texture の
  `MTLTexture.getBytes` 相当）を使う。これは実際に動いている経路。
- これで working image / 任意の guest texture を安全に CPU へ出せるようにする。
- 検証: 自前のパターン画像を read_back して一致すること。

### Phase 2: ゲストが「描けているか」の確定
- read_back で **display working image** と、**アプリのテクスチャ**を採取。
- 黒ければ fragment 側。opt-in の**デバッグ・フラグメント**（定数マゼンタ等）を
  AIR→NIR に追加（パスは変更しない＝強制クリアのようなパニックを避ける）。
- 頂点側は draw の vertex/index を CPU 側で検査（bound buffer の先頭座標）。

### Phase 3: 描画が黒でない場合の表示経路
- エンコード（`load_texels`）の global→SSBO 書きが正しいか、既知パターンで
  独立検証（小さな compute で書いて copy engine で読む）。
- `staged_copies` と DART 平面の一致、IOSurface↔DART の物理ページ比較。

### 既知の確定事項（再調査不要）
- Haswell は BDA 非対応。内部カーネルの生アドレスは global surface 経由へ
  書き換え済み（patch `0070`、フォールト無し）。
- `SHADER_WRITE` 復活で storage image 警告は解消。
- 表示パスは `load+store`（クリア配送のバグではない）。
- 表示面とエンコード面の IOSurface ID は一致。
- GPU 読み出し/2層/強制クリアは不安定（ハング/パニック）。

### ハウスキーピング
- 安定版: `target/BOOTX64.EFI.6f9fbb0c.bak`（USB と同一）。
- 経緯・実験版の SHA はこのファイルと `SUMMARY.md` に記録。
- 再開時: `git checkout haswell-wip`、`./resume-haswell-build.sh`。

> **2026-12-07（Phase 1 実装：ハングしない read-back 経路）**:
> 表示側の `copy_texture_to_buffer`（`DISPLAY_QUEUE`）を廃止し、managed
> texture の `getBytes` と同じ GPU コピー経路に置き換えた。
> - `Device::begin_image_read_back`：テクスチャを持たない working image を
>   read-back ステージングへ GPU コピー（`READ_BACK_QUEUE`）。
> - `Device::begin_display_read_back`：`display_image(surface)` の working
>   image を Rgba16Float として読み、色面 bpr・高さを返す。
> - `SharedService::begin_display_read_back` /
>   `display_read_back_complete` / `release_display_read_back`。
> - ブート `GpuScanout` は dma-buf ステージングをやめ、`ReadBack` を保持して
>   完了後に CPU で half float→BGRA 変換する。
> - working image に `TRANSFER_SRC` を追加（read-back コピーのため）。
> - 自己検証: 自前パターンを working image に置き、read-back が完全一致する
>   ユニットテストを追加（`an_image_read_back_returns_the_pattern_the_gpu_wrote`、
>   `a_display_working_image_reads_back_the_pattern_it_holds`）。
> 表示の GPU 読み出しはまだ表示には使わず、CPU 合成を維持する。

> **2026-12-07（Phase 2 着手：working image の非破壊 probe）**:
> `GopScanout::try_present_gpu` は CPU 合成を続けたまま（`Declined`）、
> - 起動後 3 present までと、その後 600 present ごとに
> - 最下層の二平面サーフェスの working image を read-back し、
> - 画面には書かず `SCANOUT gpu read ... nonblack=... first=... probe=true`
>   を記録する。
> read-back が走っている間は次の probe を開始せず、device 消失時は staging を
> 解放する。次の起動ログで `probe=true nonblack>0` ならゲスト描画は届いており、
> `0` なら描画側（fragment / vertex）を Phase 2 の後半で調べる。
> CPU 合成・カーソルの挙動は変えない。

> **2026-12-07（Boot 168 実機ログ確認：probe は動作、描画は黒）**:
> 新 read-back probe はハングせず、`SCANOUT gpu read ... probe=true` が
> 240–427s に **14 回**出たが、すべて `nonblack=0`。`GPU DCP SURFACE ...
> nonzero=0/256` も同じ。`HASVK EXEC` で停止したのではなく、513s 時点でも
> ゲストは動作継続（stop/panic なし）。515s から
> `backgroundVertex/backgroundFragment`、`fadeFragment`、
> `textVertex/textFragment` のパイプラインが起動しており、probe 時点は
> まだ UI 描画前だった可能性が高い。
> ただし probe は present 600 回ごとだったため、beachball で present が
> 約 0.1fps に落ちた後は次が来ない。**vblank flush の TSC タイマで 5 秒
> ごと**に probe するよう修正した（present 回数に依存せず、`queued()` が
> 次回時刻を過ぎたら flush を要求する）。
> USB: 新ローダ SHA-256 `98e1c411a43b081241d533a1099dc42cda5837cbaf6320013cd96e4239ca8c0c`
> （84,946,944 B）、`setup.json` は `stela_version=98e1c411a43b0812`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 169：カーソル後の黒/バックライト消灯は descriptor OOM）**:
> 296 秒で GUEST PANIC（`--stop-on-crash`）。原因は描画側ではなく、
> `GPU REFUSED out of memory ... storage=113+5/118: OutOfMemory`。
> WindowServer が 10 level の Rgba16Float テクスチャを要求した時点で
> storage image descriptor を使い切っており、テクスチャ作成に失敗して
> ゲストがクラッシュ → 画面黒・バックライト消灯。
> probe 自体は 5 秒間隔で 12 回動作し、236–290 秒のすべてが
> `nonblack=0`（描画は黒のまま）。
> 対処: `SHADER_WRITE` を明示していないテクスチャ（Core Animation の
> compute 用に暗黙追加されたもの）は storage view を **level 0 だけ**に
> する（`resource::one_storage_level`）。明示的に `SHADER_WRITE` を
> 要求したテクスチャは従来どおり全 level。
> USB: 新ローダ SHA-256 `caad0f8ca9270ab86970b7d36eef12350a9223fcd22340ab05a19564ac49f17c`
> （84,946,944 B）、`setup.json` は `stela_version=caad0f8ca9270ab8`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 170：descriptor OOM は解消、WindowServer は 580s で切断）**:
> **8142 秒安定**、`GUEST PANIC` / `OutOfMemory` なし。5 秒間隔の probe は
> 1201s まで **165 回**、すべて `nonblack=0`。
> しかし 580s に `GPU CONNECTION CLOSED id=1 process=WindowServer[149]`。
> 直前の 519/534s に
> `Rgba16Unorm/Rgba16Float 3840x2159 levels=... Managed` の作成が
> `Unsupported("a compilation deferred outside the service's lock")`、
> `phase=cpu_copy` の 100MB が `GPU LONG TURN`、
> `GPU JOB STALLED operation=0x301 waited_ms=25s running=true`。
> `MESA-INTEL ... does not have a corresponding SPIR-V format enum` も 126 回。
> 1186s に `VK_ERROR_OUT_OF_DEVICE_MEMORY`、`oom=9`（WindowServer 切断後）。
> 次: 4K Managed texture の CPU copy、pipeline job stall、storage descriptor
> の format enum 警告を調べる。

> **2026-12-08（4K Managed texture / DEFERRED 対策）**:
> 32 MiB 以上の image memory は **compile job にせず、その call の turn 内で
> 確保**する（`native::DEFER_IMAGE_MEMORY_LIMIT`）。4K 3840x2159 の
> `Rgba16Unorm`（levels=12）は約 100MB で、job として compile lock を持つと
> 後続の pipeline job が 25 秒待った（Boot 170）。`DEFERRED` 自体は
> NewTexture の正常な Pending 経路だが、この規模の確保を job にしない。
> `Managed` の CPU copy（同じ約 100MB）は CPU アクセスのため残る。
> USB: 新ローダ SHA-256 `fa80dbc3a11d4646c8a7c6b00c89cb5a8f54f57439b75d11f1f4e4a5c24ee22c`
> （84,946,944 B）、`setup.json` は `stela_version=fa80dbc3a11d4646`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 171：4K の DEFERRED/job stall は解消、sampled descriptor OOM）**:
> 4K 単体テクスチャの `DEFERRED` と `GPU JOB STALLED` は消えた。しかし
> 523s に **sampled image descriptor が 75/76 で枯渇**（
> `sampled=75+43/76 ... OutOfMemory`）。Language Chooser が 3840x5xx の
> strip を大量に作り、WindowServer（524s）と Language Chooser（528s）が
> 切断、530s に GUEST PANIC（`--stop-on-crash`）。
> 同時に share も `guest=930M limit=1322M` で `share_refuses=true`。
> probe は 53 回、520s まで全て `nonblack=0`。
> 対処: binding table を `[88, 118, 28, 2, 2]` に再配分（sampled 76→88、
> samplers 32→28、texel buffers 6+6→2+2）。
> USB: 新ローダ SHA-256 `581f7967dc98fdd0d4c55089c98e926c306252513078253a422f21471486d345`
> （84,946,944 B）、`setup.json` は `stela_version=581f7967dc98fdd0`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 172：sampled OOM は解消、pipeline compile job が完了しない）**:
> `OutOfMemory` / `share_refuses` / panic なし。少なくとも **1036 秒**動作。
> probe は 38 回、1029s まで全て `nonblack=0`。
> しかし `GPU JOB STALLED operation=0x301` が 35 回。job は
> `ran_us=49676024`（49.7s）、`slices=4017` と長時間走り続け、
> `GPU LONG JOB ms=518 taker=Waiting pe=3: its guest took no interrupt`
> も出る。WindowServer は 257/329/458/531/608/705/844/1030s に接続を閉じ、
> 新しい PID で再起動を繰り返す。画面は黒のまま。
> 次: `operation=0x301`（pipeline compile）が完了しない理由。job の CPU
> 時間／PE スケジューリング（guest が interrupt を取らない）か、該当
> pipeline の compile 時間を短縮する。

> **2026-12-08（コンパイル時間対策：ELK NIR の反復上限と loop unroll 無効）**:
> `operation=0x301` は `NewRenderPipeline`。NIR 最適化が 60〜128 秒走るため、
> `elk_nir_optimize` の do/while を **8 回で打ち切り**、
> `nir_opt_loop_unroll` を無効化した（`third_party/patches/mesa/0071-bound-nir-optimization.patch`）。
> 2 秒を超えた NIR 最適化は `ELK NIR <name> stage=... took ... ms in ... iterations`
> としてログに出す。
> USB: 新ローダ SHA-256 `7e102974a15a0c1f62c20509182e4e4cd5bb3f6d13f09e3cff4fb04217af8efe`
> （84,946,944 B）、`setup.json` は `stela_version=7e102974a15a0c1f`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 173：NIR 上限は効いたが、ELK backend が 120 秒）**:
> `ELK NIR fixed_frag_lph_cpf stage=4 took 2–5 s` が出るようになり、NIR 最適化は
> 短縮された。しかし `GPU JOB STALLED operation=0x301` は残り、job は
> `ran_us=128962829`（129s）まで走る。**NIR の後段（`elk_fs_visitor` の
> optimize/register allocation）**が本命と判明。WindowServer は 246/309/457/
> 527/606/692/755/830/1027/1095/1146s に再接続。probe は 44 回、1218s まで
> すべて `nonblack=0`。
> 対処: `elk_fs_visitor::optimize` の do/while を 8 回で打ち切り、
> `fixed_frag_lph_cpf` は register allocation の scheduler を 1 回だけ試す。
> 2 秒超は `ELK FS <name> took ... (postprocess ..., v8 ...)` をログ。
> `third_party/patches/mesa/0072-bound-the-fixed.patch`。
> USB: 新ローダ SHA-256 `65c3f381e5f1cace0bfa8179e2ad9f6d4623aea708f43d1eccdfb3cfd9c5c77c`
> （84,947,456 B）、`setup.json` は `stela_version=65c3f381e5f1cace`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 174：ELK backend の v8 が 160 秒と確定）**:
> `ELK FS fixed_frag_lph_cpf took 166672 ms (postprocess 6606, v8 160009)`
> など 3 回。NIR は 5–6 秒だが、`run_fs` の **v8 backend が 150–172 秒**。
> optimize 8 回上限と scheduler 1 回では足りない。WindowServer は 242/
> 442/642/1082s に再接続。probe は 64 回、1081s まで全て `nonblack=0`。
> 対処: `run_fs` 内を `nir_to_elk` / `optimize` / `allocate_registers` に
> 分けてログ（`ELK FS fixed run took ...`）。`0073-time-the-fixed.patch`。
> USB: 新ローダ SHA-256 `0366050bd659e9722cf57d4a185abd6274d06542cb1a981820587bdaed10e788`
> （84,947,968 B）、`setup.json` は `stela_version=0366050bd659e972`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 175：150 秒の内訳は optimize 50 秒＋registers 105 秒）**:
> `ELK FS fixed run took 158326 ms (nir_to_elk 540, optimize 49952,
> registers 107833)` など 3 回。`nir_to_elk` は 0.5 秒で、ELK の
> **IR 最適化 50 秒＋レジスタ割当 105 秒**が本体。`fixed_frag_lph_cpf` は
> optimize を 2 回までにし、**`assign_regs_trivial`**（GRF を順に割り当てる
> だけ）を使う。GRF に収まらなければ速やかに失敗する。
> WindowServer は 255/455/643/1048s に再接続。probe は 56 回、1047s まで
> 全て `nonblack=0`。
> USB: 新ローダ SHA-256 `945911ed31e698ae090421271cd2ffb6d67ac3fde8fcfdb02b352d6f4903ff58`
> （84,948,992 B）、`setup.json` は `stela_version=945911ed31e698ae`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 176：trivial 割当は成功、optimize が 20–53 秒残る）**:
> `ELK FS fixed run took 55172 ms (nir_to_elk 576, optimize 53291,
> registers 1304)`、`22168 ms (optimize 20817, registers 1140)`。
> **レジスタ割当は 1 秒台に短縮**したが、ELK IR 最適化が 20–53 秒残り、
> WindowServer は 254/318s に再接続、320s に GUEST PANIC。
> probe は 0 回（描画前に停止）。
> 対処: `fixed_frag_lph_cpf` は **ELK IR の最適化ループを丸ごとスキップ**し、
> 必須の lowering（pack/simd/barycentric/logical send/regioning など）だけ
> 通す（`0075-skip-elk-ir.patch`）。
> USB: 新ローダ SHA-256 `235aa147ad6f2c4e78d68c0da2231f7d40646747f8e9b25fb9cf6171eeddab23`
> （84,948,992 B）、`setup.json` は `stela_version=235aa147ad6f2c4e`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 177：最適化スキップでも 99 秒、WDT パニック）**:
> `ELK FS fixed run took 99102 ms (nir_to_elk 376, optimize 97758,
> registers 967)`。IR 最適化ループをスキップしても、必須 lowering と
> post-loop の処理で **97 秒**残る。job が CPU2 を長時間占有し、
> 345s に `WDT timeout: CPU 2 failed to respond` で **GUEST PANIC**、
> ブラックアウト。probe は 0 回。
> 原因の generic Vfx shader は巨大（`host_memory.rs`: 42,529 NAK
> instructions、約 4,800 blocks）。ELK/Haswell のコンパイルは 100 秒規模で、
> WindowServer のタイムアウトと guest watchdog の両方に当たる。
> 次候補: (a) compile job を boot CPU に固定して WDT を避ける、
> (b) `fixed_frag` の fallback shader、(c) caller が消えても compile を
> 完走させて cache する。

> **2026-12-08（Boot 177 対策：compile を boot CPU に固定＋queued compiler を保持）**:
> `gate::run_job` は **parked job を boot CPU 以外の PE に取らせない**。
> guest の watchdog は自 PE がゲスト外にいる時間を数えるため、CPU2 の WDT を
> 避ける。boot CPU は 100 ms 間隔で Linux に譲りながら slice を回す。
> `disconnect` は閉じた connection の **queued compiler job を 1 つ保持**する
> （backend の image/buffer job は従来どおり破棄）。generic Vfx shader の
> 約 1 分の compile を完走させ、結果を cache して次の WindowServer 再接続で
> 使う。ELK の最適化スキップ（0075）は revert した（0076）。
> USB: 新ローダ SHA-256 `4a81771eb6d367d3bcf9d14801fcb569f0c118d540df9cbf37cf57fd472ecd51`
> （84,948,992 B）、`setup.json` は `stela_version=4a81771eb6d367d3`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 178：WDT は消えたが WindowServer 切断直後に panic）**:
> boot CPU 固定で `WDT timeout` は出なくなった。しかし 240.243s に
> `GPU CONNECTION CLOSED id=1 process=WindowServer[149]`、242.764s に
> `GUEST PANIC ... no panic header`。`ELK FS` の長時間 compile は出ず、
> `GPU JOBS` は約 1 秒。queued compiler job を保持したことが原因の可能性が
> あるため、candidate 2 を revert し、**boot CPU 固定だけ**を残した。
> USB: 新ローダ SHA-256 `5bdaf5a137392206a7f23b7b8b12d366355cd35b163bf3dfde3f9099c9dee790`
> （84,948,992 B）、`setup.json` は `stela_version=5bdaf5a137392206`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 179：WDT/panic 解消、generic Vfx の compile が完走し cache 保存）**:
> boot CPU 固定で `WDT timeout` も `GUEST PANIC` も出ず、530s に
> `STELA RESTART`。WindowServer は 251/312/373/423/472/517s に再接続。
> 433s に
> `ELK FS fixed run took 173499 ms (nir_to_elk 1083, optimize 170341,
> registers 2074)` が **完走**し、519s に
> `PIPELINES written bytes=591660 compiles=16 groups=5` として cache を保存。
> probe は 0。次の起動で `GPU COMPILER restored` が増え、173 秒 compile が
> cache で置き換わるかを確認する。

> **2026-12-08（Boot 180：cache は fixed_frag に効かず、181 秒 compile 再発）**:
> `ELK FS fixed run took 181288 ms (nir_to_elk 762, optimize 178396,
> registers 2129)`。`GPU COMPILER restored=6/18` のままで fixed_frag は
> restore されず、`PIPELINES written` も 0。WindowServer は 250/311/372/
> 431/477s に再接続し、483s に `GUEST PANIC ... no panic header`。probe は 0。
> `pipeline.bin` の cache は generic Vfx shader には効かない。残る候補は
> fixed_frag の **fallback shader** のみ。

> **2026-12-08（fallback 実装：fixed_frag をマゼンタ単色に）**:
> `elk_compile_fs` で `fixed_frag_lph_cpf` の巨大 NIR を捨て、
> `nir_builder` で **location 0 に RGBA マゼンタを store する単純な
> フラグメントシェーダ**をコンパイルする（`0077-magenta-fallback-for.patch`）。
> 42k 命令の ELK compile を避け、pipeline 作成と表示経路が生きているかを
> 確認する。描画内容は正しくない（マゼンタ）が、probe が `nonblack > 0` に
> なれば表示経路は通っている。
> USB: 新ローダ SHA-256 `d49de7a84594020b520523075fb9de528777bfe6f7b41e6235c1f2a4297525aa`
> （84,949,504 B）、`setup.json` は `stela_version=d49de7a84594020b`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（fallback 後：カーソルは出るが probe は黒、全 fragment magenta 診断）**:
> fixed_frag fallback で `ELK FS` の 180 秒 compile は消え、panic なしで
> 530 秒まで動作。WindowServer は 253/343/423s に再接続し、probe は 14 回
> 動いたが **すべて `nonblack=0`**（464–530s）。fallback のマゼンタは
> display working image には出ていない。
> 診断として **全 fragment shader をマゼンタ単色に置換**した
> （`0078-diagnostic-magenta-fallback.patch`）。これで main layer の
> fragment 出力が表示面に届くかを確認する。
> USB: 新ローダ SHA-256 `bebf426fa7cea8d064e2f91b0cf231a296b7072d4ad6820288b3e0a16bcd9be8`
> （84,949,504 B）、`setup.json` は `stela_version=bebf426fa7cea8d0`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（全 fragment magenta：非黒到達、画面は灰色縦縞）**:
> `ELK FS magenta fallback active`。probe は 39 回、すべて
> `nonblack=66048 first=Some((0,0,[0,0,0,255]))`。
> `SCANOUT present n=1 ... nonblack=66048
> first=Some((0,0,[0,0,255,255]))`、
> `GPU DCP SURFACE ... word=0x0000ffff nonzero=256/256`。
> **fragment → working image → DCP plane まで色が届いた**（従来の全黒ではない）。
> 画面が灰色の縦縞なのは channel/format/stride の不一致。
> panic/WDT なしで 704s まで動作。次は working image の画素値、CPU の
> `xr10_row` デコード、scanout の形式を突き合わせる。

> **2026-12-08（pixel 診断ログ追加）**:
> working image の R/G/B を half-float のビットで、CPU 合成後のフレームを
> BGRA で、それぞれ `x=0..3, y=0..1` についてログする。
> - `GPU READ PIXEL n=... x=... y=... r=0x... g=0x... b=0x... a=0x...`
> - `SCANOUT PIXEL n=... x=... y=... bgra=[...]`
> これで、どの段でマゼンタ・縦縞・チャネル入れ替えが起きるかを特定する。
> USB: 新ローダ SHA-256 `3252bb5cf08811c9ac79e523f5673b56ad4985d065b9ad0fae77254dc7b75dfd`
> （84,951,040 B）、`setup.json` は `stela_version=3252bb5cf08811c9`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 183：縞は CPU 合成フレーム内で発生）**:
> `SCANOUT PIXEL n=1 x=0 bgra=[255,0,0,255]`（青）、
> `x=1 bgra=[255,255,255,255]`（白）が交互。`SCANOUT present
> nonblack=66048`、DCP `word=0x0000ffff nonzero=256/256`。
> つまり縞はファームウェア側ではなく、**CPU composer / `xr10_row` の
> デコード時点で既に生成**されている。`GPU READ PIXEL` は最初の完了 probe が
> `n=4` だったため出ていなかった（`n<=8` に修正）。
> USB: 新ローダ SHA-256 `4c2827bd672fe751d79581287639ec3f59175f1de03e81dbb56c1feffad97ade`
> （84,951,040 B）、`setup.json` は `stela_version=4c2827bd672fe751`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 185：working image の正体と half 変換のバグ）**:
> `GPU READ surface=4 base_layer=0 layers=1 extent=1366x768`。
> `GPU READ PIXEL` の生 half bits は
> `r=0x0000 g=0x3f80 b=0x0000 a=0x0000/0x3f80`（列ごとに alpha 0/1）。
> `0x3f80` は half の 1.875 であり magenta ではない。さらに
> `half_to_f32` が exponent のシフトを誤っており（`<<23` に入れる前に
> `>>10` していない）、probe の `first=[0,0,0,255]` 表示も CPU present の
> 変換も壊れていた。修正済み。
> 重要: `display_image` は `tested_copies` の *最初の* COLOR オブジェクトを
> 選んでいた。`color_copy`（framebuffer read 用の R32Uint 4B コピー）が
> 先に作られていると、8B/texel として読む probe は誤った画像を読む。
> `TestedCopyObject.working` を追加し、`extended_working` が作った
> working image だけを読むよう修正。`views`（attachment view 数）と
> surface 上の全テクスチャ（views/COLOR コピー数/working 数）もログする。
> さらに `GPU DCP SURFACE` に plane の `words[0..4]`、`size`、`stride` を追加。
> USB: 新ローダ SHA-256 `ef69b8bd41fe10208fd41fc9102ad0da5bcc3af2e72c0c423facb2a3fbf7799c`
> （84,957,184 B）、`setup.json` は `stela_version=ef69b8bd41fe1020`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 186：fallback の即値が half として書かれていた）**:
> `GPU READ surface=4 texture=10 views=1 pixel_format=Rgb10A8_2pXr10
> working=Some(R16G16B16A16Sfloat) base_layer=0 layers=1 extent=1366x768
> textures=[(1,1,1,1),(10,1,1,1)]`。probe は正しい working image を読んでいる。
> `GPU READ PIXEL` は `r=0x0000 g=0x3f80 b=0x0000 a=0x0000/0x3f80`。
> これは `0x3f800000`（= 1.0f）のビットを **2 つの half**（0x0000, 0x3f80）
> として書いたもの。つまり fallback の即値 magenta が、16-bit render target
> への store で f32→f16 変換されず、ビットが分割されていた
> （0x3f80 は half の 1.875）。
> `GPU DCP SURFACE ... words=[0x0000ffff,0xffffffff,0x0000ffff,0xffffffff]
> size=1366x768 stride=5504`。これは magenta (1,0,1,1) を **RGBA16_UNORM**
> として書いたバイト列 (ffff 0000 ffff ffff) と同じで、plane も即値ビットの
> 影響を受けている。
> 対策: fallback を即値ではなく **fragment 座標から作る runtime 値**に変更
> （x=0 で magenta、x とともに green が増える）。`0079-runtime-fill-for.patch`。
> これで f32→f16 変換が正しく挿入されるかを確認する。
> USB: 新ローダ SHA-256 `7e9eb1ecc7bc51e051d4ab292fa97e6191bf2a4e6558425630da9067b63150f4`
> （84,957,184 B）、`setup.json` は `stela_version=7e9eb1ecc7bc51e0`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 187：runtime fill で画面が帯状のグラデーションに）**:
> 画面は 1px 縞から青/桃/水色の **広い縦帯**に変化。fragment 出力が表示まで
> 届いている。`GPU READ PIXEL`（8B/texel で読んだ場合）は
> `x=0: 00 00 80 3f 00 00 00 00`、`x=1: 00 00 80 3f 00 00 80 3f`、
> `x=2: 00 20 80 3f 00 00 80 3a`、`x=3: 00 20 80 3f 00 20 80 3f`。
> これを **RGBA32F** として読むと
> texel0=(1.0, 0.0, 1.0, 1.0)、texel1=(1.00098, 0.00098, 1.00098,
> 1.00098) で、まさに runtime fill のグラデーション。
> つまり working image は実際には **R32G32B32A32_SFLOAT (16B/texel)** で、
> ログの `R16G16B16A16Sfloat` は作られたときの想定と食い違っている。
> GPU read-back は working image の実際の format を使い、texel 16B を
> f32 としてデコードするよう修正。`display_image` は実際の working
> format も返す。これで probe / present が正しい値で読める。
> USB: 新ローダ SHA-256 `88c22f687aa52129b2570591c5a7ebd49de94a187fbfccc308d40349e8f922f4`
> （84,957,184 B）、`setup.json` は `stela_version=88c22f687aa52129`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 188：working image は実は 32F、32F に揃える）**:
> `GPU READ surface=4 texture=10 views=1 pixel_format=Rgb10A8_2pXr10
> working=Some(R16G16B16A16Sfloat)` と出るのに、テクセルは 32-bit float の
> 並び（`00 00 80 3f` = 1.0f）。read-back を 16B/texel として解くと
> texel0=(1.0,0,1.0,1.0)、texel1=(1.00098,0.00098,1.00098,1.00098) で
> runtime fill と一致。つまり Haswell の render target write は 32-bit
> 成分を書き、宣言した 16F と食い違ってメモリは実質 32F になっていた
> （そのため plane encode が half として読んで壊れていた）。
> 対策: working image を **R32G32B32A32Sfloat**、raw view を
> **R32G32B32A32Uint** にし、attach view も 32F、pipeline の color format も
> 拡張プレーンでは 32F にした。texel kernel（encode/decode）は working
> image を 4 つの 32-bit 成分（f32）として読み書きするよう変更。
> Boot 188 のローダは SHA `88c22f687aa52129b2570591c5a7ebd49de94a187fbfccc308d40349e8f922f4`。
> 次のローダ SHA-256 `635f8046acab88f0c513692de2aa9e389065f086870b32a1d836e65738d7ffc6`
> （84,957,184 B）、`setup.json` は `stela_version=635f8046acab88f0`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 189：working image は正しい、device copy に encode 済み）**:
> `GPU READ surface=15 texture=10 ... working=Some(R32G32B32A32Sfloat) base_layer=0
> layers=1 extent=1366x768`、`GPU READ PIXEL texel=16`:
> x=0 `(1.0,0,1.0,1.0)`、x=1 `(1.00098,0.00098,...)`、x=2 `(1.00195,...)`、
> x=3 `(1.00293,...)`。probe の `first=[255,0,255,255]` = magenta。
> `GPU EXTENDED ... copied=1/1049088 ... copy=true encode_stores=true` で
> encode は device copy に書いている。しかし DCP が読む guest RAM の plane は
> `words=[0x0000ffff,0xffffffff,0x0040ffff,0xffffffff]` のまま（raw shader
> store が Haswell で guest RAM に届かない、または stale）。
> `IOMFB composes on the CPU`。画面は firmware framebuffer（GopScanout）なので
> GPU 合成経路（device copy を使う）は使われていない。
> 対策: 正しい **working image を GPU read-back で読み、staged frame に
> present** するようにした（5 秒ごと）。plane/CPU 合成を迂回して、ゲストの
> fragment 出力を直接画面に出す。カーソル層はこの経路では合成されないため、
> 次の段で合成する。
> USB: 新ローダ SHA-256 `7f02f6d649c8f6945e5a310a4340675566de4c8be69fa900210febc4af6c4645`
> （84,957,184 B）、`setup.json` は `stela_version=7f02f6d649c8f694`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 190：working image の 5 秒表示を確認、常時化へ）**:
> 画面に 5 秒おきに working image が表示される（青系グラデーションの繰り返し）。
> グラデーションの繰り返しはゲストがタイル単位で描くため `gl_FragCoord` が
> タイル内でリセットされる診断柄の性質。表示経路自体は動作している。
> 対策:
> - working image の present を 5 秒 → **0.1 秒**（10 Hz）に
> - CPU 合成（guest plane）がフレームを上書きしないよう、GPU 表示中は
>   `present` / `try_present_rows` を無視
> - fallback を **solid magenta の即値**に戻す（working image が 32F になった
>   ので即値の half 分割バグは起きない想定）
> これで画面が **一様な magenta** になれば working image → 画面の経路が確定。
> USB: 新ローダ SHA-256 `1b4a3065c7491d5fbee5ad832f8afbb7f245cc144873ef38b0756d472a54b034`
> （84,956,672 B）、`setup.json` は `stela_version=1b4a3065c7491d5f`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 191：一様マゼンタ成功 → fallback を外す）**:
> 400 秒付近で **一様な magenta** が表示された。working image → GPU read-back
> → 画面の経路が確定。カーソルはこの経路では合成していないため出ない。
> 次: 診断用の全 fragment magenta fallback を削除し、ゲスト本来の shader を
> コンパイルさせる（`fixed_frag_lph_cpf` は従来 ~180 秒。cap は維持）。
> 実コンテンツが working image に出れば、同じ経路で macOS の画面が出る。
> USB: 新ローダ SHA-256 `15e515969860cc72a45d0c19fc5a918c40cbbf7d1f60928792f849b1cdf8046e`
> （84,956,672 B）、`setup.json` は `stela_version=15e515969860cc72`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 192：fallback 無しで 400 秒付近に停止）**:
> `fixed_frag_lph_cpf` の再コンパイル（`0x301`）が 30 秒以上 GPU サービスを
> 占有し、さらに 10 Hz の working-image read-back（16 MB）がブート CPU を
> 奪い合ってコンパイルが進まず、WindowServer が落ちて停止。
> `GPU JOB STALLED operation=0x301 ... running=true` が継続、
> `GPU JOBS ran=1 total_us=36183795`。
> 対策: read-back を **1 Hz** に落としてコンパイルに CPU を譲る。
> fallback は外したまま（実 shader をコンパイル）。
> USB: 新ローダ SHA-256 `38baa7ddb1b9e2881955ea37b917993fa2ea25c6aa0f835d74703b46ac6cf068`
> （84,956,672 B）、`setup.json` は `stela_version=38baa7ddb1b9e288`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 193：実 shader で sampler ヒープ枯渇 → パニック）**:
> 1 Hz で `fixed_frag_lph_cpf` のコンパイルは完了（`GPU JOBS ran=1
> total_us=36523836`）したが、その後
> `GPU REFUSED out of memory in operation 520 ... samplers=27+20/28`、
> `WindowServer[304] a sampler: out of memory`、続いて
> `GUEST PANIC no panic header` → `STELA STOPPED code=0x15; power off`
> （バックライト消灯の黒画面）。
> sampled=7+4/88、storage=3/118 は余っているので、storage を削って sampler を
> 増やす: heap を `[88,118,28,2,2]` → **`[88,88,58,2,2]`**。
> USB: 新ローダ SHA-256 `f4ca65350aaa00a1b0f6d4fa61142a8b2f30f39c226242bbd5b778d7459b07a5`
> （84,956,672 B）、`setup.json` は `stela_version=f4ca65350aaa00a1`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 194：sampler 修正は有効、巨大 shader の compile で WDT）**:
> `samplers=28+20/58` で sampler OOM は解消。しかし fallback 無しでは
> `fixed_frag_lph_cpf` のコンパイルが `GPU JOBS ran=7 total_us=37188588`
> （約 37 秒）かかり、その間に
> `WDT timeout: CPU 2 failed to respond` → パニック。
> 対策: **`fixed_frag` だけ** magenta fallback に戻す（他の fragment shader は
> 実物をコンパイル）。Vfx レイヤーは magenta になるが、それ以外の UI が出るか
> 確認する。`0082-fixed-vfx-shader.patch`。
> USB: 新ローダ SHA-256 `c4b993933e1cad915d6eb3bb84f994528457f8eb64044da1dad5ee86059796a0`
> （84,957,184 B）、`setup.json` は `stela_version=c4b993933e1cad91`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 195：パニックなし、ただし画面は黒）**:
> `fixed_frag` のみ fallback で WDT/パニックなし、485 秒まで動作。しかし
> 画面は黒（バックライトあり）。`GPU DCP SURFACE ... nonzero=0/256`（guest
> plane はゼロ）、`GPU RENDER ... clear=true clear=[0,0,0,0]`。
> `MESA-INTEL: error: Bound a image to a descriptor ... does not have a
> corresponding SPIR-V format enum` が 361 秒以降に多発。32F working image の
> raw uint view を guest shader が storage image として読む際の不一致で、実
> shader の読み出しが失敗している可能性。
> 診断: present の結果を n<=40 まで常時ログ（`SCANOUT gpu read ... first=...`）
> して、working image に実コンテンツが入っているかを見る。
> USB: 新ローダ SHA-256 `3a3251ea1d2c543730fd724568f108c6940b4949ef63b6103ebfcd8d1416adc6`
> （84,957,184 B）、`setup.json` は `stela_version=3a3251ea1d2c5437`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 196：storage image ヒープ枯渇）**:
> `samplers=8/58` は余る一方、
> `storage=87+4/88 ... storage image descriptors in_use=87 count=88: OutOfMemory`
> で WindowServer が texture を作れず描画停止（黒）。working image の probe は
> 236〜239 秒時点で `nonblack=0`（描画開始前）。
> 対策: heap を `[78,106,50,2,2]` に（storage 88→106、samplers 58→50、
> sampled 88→78）。`fixed_frag` のみ fallback は継続。
> USB: 新ローダ SHA-256 `f5f6744071755addfd9eaf9a83c4dbdff1dce4c2263b41d331232a2a1d166c50`
> （84,957,184 B）、`setup.json` は `stela_version=f5f6744071755add`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 197：storage OOM 解消、実 shader の draw が拒否され黒）**:
> `GPU REFUSED out of memory` は解消、パニック/WDT なし。しかし working image は
> `nonblack=0 first=None`（完全な黒）。`MESA-INTEL: error: Bound a image to a
> descriptor where the descriptor does not have NonReadable set and the image
> does not have a corresponding SPIR-V format enum` が多発し、実 shader の draw が
> 拒否されている。32F working image の raw view を storage image として読む
> 形式の不一致が原因。Mesa/hasvk 側の修正が必要。
> いったん global magenta fallback に戻して安定表示を回復（sampler/storage の
> ヒープ修正は維持）。`0083-solid-magenta-again.patch`。
> USB: 新ローダ SHA-256 `0b05552177dbc5c6a311eb5312a8f01638ff08b9ec8688f80848ae3047422443`
> （84,956,672 B）、`setup.json` は `stela_version=0b05552177dbc5c6`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 198：367 秒で全面マゼンタ、安定ベースライン確認）**:
> global magenta fallback + sampler/storage ヒープ修正 + working image 直接表示
> で、367 秒付近に全面マゼンタ。パニック・黒画面なし。以降の実 shader 作業の
> ベースラインとする。
>
> **2026-12-08（upstream v0.6.5 をマージ）**:
> upstream `v0.6.5`（0.6.2 から 305 commits）を haswell-wip にマージ
> （merge commit `dcfa9e546`、workspace version 0.6.5）。
> 主な取り込み: 長い pipeline compile の background 化 / set_aside、backlight
> props、guest session の display_closed、task_stop 診断など。ローカルの
> Haswell 変更（32F working image、working image の直接表示、ヒープ再配分、
> BacklightPower、fault 診断）は維持。Mesa の submodule pointer は upstream と
> 同じ `ddaf85e` で、patches 0071–0083 はそのまま適用。
> 0.6.5 のビルド成功（workspace version 0.6.5）。
> USB: 新ローダ SHA-256 `e5a4177375ae53f094b236769116e8ea5a356302156dd5c3af28d6e505c40b7a`
> （85,650,432 B）、`setup.json` は `stela_version=e5a4177375ae53f0`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（0.6.5 + 実 shader、fallback 解除）**:
> 0.6.5 の background / set_aside compile を使い、全 fragment shader の
> magenta fallback を削除（`0084-compile-the-real.patch`）。
> 長い `fixed_frag_lph_cpf` は background で走り、WindowServer の watchdog と
> 競合しない想定。working image の直接表示（1 Hz）は維持。
> USB: 新ローダ SHA-256 `77514bfe8de16f32893bba4cd8616f8bb2d25d187dc6d0e7e0b8ddbc729fea6a`
> （85,650,432 B）、`setup.json` は `stela_version=77514bfe8de16f32`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（起動失敗：stela.cfg が 0xFF で破損）**:
> 0.6.5 のローダが `stela.cfg is not UTF-8` で停止。ESP の `stela.cfg`
> （134 B）と `choices.cfg`（495 B）が **全バイト 0xFF** に化けていた
> （`disk.cfg` と `setup.json` は無事）。`setup.json` の `options`
> （`--system --storage @disk ... --guest-pes 8`）を `stela.cfg` に書き戻して
> 復元。`choices.cfg` は壊れたままだが、メニューが使えないだけで起動は
> 続行する（`CHOICES refused` ログ）。再発時は `stambha repair`（要 TTY/sudo）
> で record から両方書き戻すのが確実。
>
> **2026-12-08（0.6.5 実 shader：sampler を 78 に再配分）**:
> Boot 201（実 shader）で `samplers=38+30/50` が枯渇し、WindowServer が
> 313/330/349/366 秒に再接続を繰り返して panic。sampled/storage はそれぞれ
> ~16 / 3 しか使っていないため、heap を **`[78,78,78,2,2]`** に均等化。
> USB: 新ローダ SHA-256 `8d77843a7f02f2efbc8de955da1eec567eb359f3d28b2b7e5e0f66253ea203be`
> （85,650,432 B）、`setup.json` は `stela_version=8d77843a7f02f2ef`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 202：0.6.5 background でも 37 秒単発 compile で WDT）**:
> `GPU JOBS ran=6 total_us=37155758`（37 秒）→
> `WDT timeout: CPU 1 failed to respond` → panic。0.6.5 の background /
> set_aside は「2 本目の長い compile」を逃がす仕組みで、単発の
> `fixed_frag_lph_cpf` には効かない。sampler は容量内
> （`38+30/78` は in_use+retiring/count）。global magenta fallback を復帰し、
> 0.6.5 のマージとヒープ修正 `[78,78,78,2,2]` は維持。
> `0085-keep-the-magenta.patch`。
>
> **2026-12-08（超大 shader だけ set aside、他は実コンパイル）**:
> 単発 37 秒 compile を避けるため、`fixed_frag_lph_cpf` と
> **NIR 命令数 > 12000** の fragment shader だけを magenta fill に置換。
> それ以外は実物をコンパイルする。`ELK FS set aside <name>` を最大 16 件
> ログに出す。`0086-set-aside-oversized.patch`。
> USB: 新ローダ SHA-256 `cc2dfcdb22417aee1720229f6f562db6d5f187a76564ce5b0c34c5bf3ec8d397`
> （85,650,944 B）、`setup.json` は `stela_version=cc2dfcdb22417aee`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 204：全 surface を巡回 probe）**:
> macOS は `presented_60s=2969`、`[WindowServer, MenuBarAgent, Language
> Chooser]` で活発に描画。しかし最下層 surface の working image は黒。
> 表示は複数レイヤー（ウィンドウ＋カーソル）なので、フレーム内の **全 Xr10
> surface** とその全テクスチャを巡回して probe するよう変更。ログは
> `SCANOUT gpu read ... surface=<id> texture=<id> ... nonblack=<n>`。
> USB: 新ローダ SHA-256 `cf9dbba0391ca2b9ec372c4dbf9c48ef6da4ddaa47b3493344985903de169d71`
> （85,655,552 B）、`setup.json` は `stela_version=cf9dbba0391ca2b9`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 205：全 surface でも黒 → device copy を読む）**:
> `presented_60s=891`、`[WindowServer, MenuBarAgent, Language Chooser]` で
> 描画中だが、全 surface/texture の working image は `nonblack=0`。
> そこで **encode が書く device copy（XR10 codes）** を GPU の buffer copy で
> host に読み出し、`xr10_row` で BGRA にデコードして表示する経路を追加。
> `begin_buffer_read_back` / `begin_display_planes_read_back`。
> 読み出しフレームは `codes=true` として flush でデコード・提示する。
> USB: 新ローダ SHA-256 `309be7c0995e6d704b388f67ee3b761efdd880af5d60f778954c28339cf85285`
> （85,657,600 B）、`setup.json` は `stela_version=309be7c0995e6d70`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（診断：shader 名と storage image 形式）**:
> `ELK FS name <shader>` を最大 64 件、`NonReadable` エラーに VkFormat を
> 追加（`0087-log-fragment-shader.patch`）。表示 surface 11 / texture 10 を
> 書く shader と、hasvk が拒否する storage image の形式を特定する。
> USB: 新ローダ SHA-256 `b6568d87579db24a4d33a6b458d9b7f738f554971c26638630b0660c226518e1`
> （85,657,600 B）、`setup.json` は `stela_version=b6568d87579db24a`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（診断：attachment clear を magenta に）**:
> コンパイルされた fragment shader は `fixed_frag_lph_cpf`（set aside）、
> `attachment_clear_frag_lph`、`BLORP-clear/copy`、`SimpleTextureFragment` のみ。
> `NonReadable` の形式は VkFormat 0（UNDEFINED）。
> 表示 storage（surface 11/texture 10）の書き手を切り分けるため、
> `attachment_clear_frag` だけ magenta に（`0088-fill-attachment-clears.patch`）。
> 画面が magenta なら表示は「クリア」、黒のままなら
> `SimpleTextureFragment` のサンプル元が黒。
> USB: 新ローダ SHA-256 `809b85e4c2493263d6db4a67d41d36eb4079403bafd62d73f9c90780c5d6c596`
> （85,658,112 B）、`setup.json` は `stela_version=809b85e4c2493263`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 208：clear を magenta にしても device copy は 0）**:
> `attachment_clear_frag_lph` を set aside したが、device copy 経路の
> `nonblack=0` のまま。device copy を優先したため **working image を読まなく
> なっていた**のが原因。working image 優先に戻し、device copy は
> フォールバックに変更。clear の magenta が working image に出るか確認する。
> USB: 新ローダ SHA-256 `12c9ba1b3f1d23f12cabbc9ab5b4e277392c37c59488c46bcd494bf3993e37fb`
> （85,658,112 B）、`setup.json` は `stela_version=12c9ba1b3f1d23f1`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（実 shader をコンパイル + probe を 180 秒遅延）**:
> set aside を全部外して実 shader（`fixed_frag_lph_cpf` 含む）をコンパイル。
> 単発 37 秒 compile にマシンを独占させるため、**DCP 初回提示から 180 秒間は
> display probe を開始しない**（`GpuScanout.start_after`）。
> これで WDT を避けつつ、実 UI が working image に出るか確認する。
> `0089-compile-the-real.patch` / `0090-keep-fixed-frag.patch`。
> USB: 新ローダ SHA-256 `4d8e9dc46ea2c571a38143354129f62624bb2154b094a96729342f56393e28ca`
> （85,657,600 B）、`setup.json` は `stela_version=4d8e9dc46ea2c571`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08/09（compile を boot CPU に固定）**:
> Boot 210 で probe 遅延中でも 36.6 秒 compile 後に
> `WDT timeout: CPU 2 failed to respond`。0.6.5 の background compile が AP で
> 走り、その AP の guest が数秒間戻れないため。`run_job` の pin を
> 「parked な call のみ」から **「job が待っている間は boot CPU のみ」** に拡大。
> `5b90ba3e9e530684`（85,657,600 B）、`stela_release=0.6.5`。
> USB: 新ローダ SHA-256 `5b90ba3e9e530684ec29c7c2faae9ebd55231776478218c1493bdfc2b450e479`。
>
> **2026-12-09（Boot 211：CPU WDT は解消、WindowServer が飢えて panic）**:
> boot CPU 固定で CPU WDT は出なくなったが、`GPU JOBS waiting=true ran=0` が
> 続き、WindowServer が 14 回クラッシュ。`userspace watchdog timeout: no
> successful checkins from WindowServer in 120 seconds` で 506 秒に panic。
> pin が強すぎて job が実行されないのが原因。
>
> **2026-12-09（区切り：安定 magenta ベースラインへ）**:
> global magenta fallback、working image 優先、1 秒 probe、heap `[78,78,78,2,2]`、
> `stela.cfg` 復元の 0.6.5 ビルドに戻した（pin は parked のみに戻す）。
> 作業ツリーは `f0df812a8` としてコミット。
> USB: 新ローダ SHA-256 `3d33c6f223a5fae0883b2840026edb61476030b968de55f645d131e3fb36f634`
> （85,657,600 B）、`setup.json` は `stela_version=3d33c6f223a5fae0`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。
>
> **2026-12-08（Boot 203：WDT 解消、しかし working image は黒）**:
> `ELK FS set aside fixed_frag_lph_cpf` のみで、他の shader は実コンパイル。
> WDT / panic なしで 444 秒まで動作。macOS は
> `clients=[WindowServer, MenuBarAgent] presented_60s=25` と描画中。
> しかし probe の working image は `nonblack=0 first=None`、DCP plane も
> `nonzero=0/256`。同じ IOSurface 上に複数テクスチャ（id 3 と 10）があり、
> probe が読む working image と WindowServer の描画先が別人の可能性。
> 対策: surface 上の全テクスチャの working image を 1 秒ごとに切り替えて
> read-back し、`SCANOUT gpu read ... texture=<id> ... nonblack=<n>` を出す。
> 読み出したフレームはそのまま表示する。
> USB: 新ローダ SHA-256 `faf08069a228c7d8be62df7bce3ec90c0b35916b03c42ea88a8756926857bb09`
> （85,654,016 B）、`setup.json` は `stela_version=faf08069a228c7d8`、
> `stela_release=0.6.5`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

> **2026-12-08（Boot 184：working image は magenta ではなく緑/alpha の縞）**:
> `GPU READ PIXEL` の実測:
> `x=0 r=0x0000 g=0x3f80 b=0x0000 a=0x0000`、
> `x=1 r=0x0000 g=0x3f80 b=0x0000 a=0x3f80` が交互。
> `g=0x3f80` は half-float 1.0 で、全 fragment magenta fallback の色
> （R=1,B=1）ではない。CPU present の青/白縞はこの緑/alpha 縞を
> encode/CPU decode した結果。つまり：
> - display surface は fragment fallback が効かない経路（compute/encode）
>   で書かれている、または
> - probe が読む array layer が rendered layer ではなく mirror/encoded layer
> の可能性。次は `base_layer` と surface を書くパスを確認する。

> **2026-12-08（layer 情報ログ追加）**:
> `display_image(surface)` の `base_layer` / `layers` / `extent` を
> `GPU READ surface=... base_layer=... layers=... extent=...` として出す。
> working image が緑/alpha の縞なので、probe が rendered layer を読んでいるか
> mirror/encoded layer を読んでいるかを切り分ける。
> USB: 新ローダ SHA-256 `19901f6ca8ab6dd8f75ff7234bedaefa4621ea231f5499ce3fb1bf63a09e242d`
> （84,952,576 B）、`setup.json` は `stela_version=19901f6ca8ab6dd8`、
> `stela_release=0.6.2`。安定版は `target/BOOTX64.EFI.6f9fbb0c.bak`。

---


> **2026-12-07 20:20 更新（強制マゼンタ→ゲストパニック、USBを安定版へ）**:
> マゼンタ強制（CPU合成＋表示パスを強制クリア）は Boot 167 で
> `GPU RENDER ... clear=true` の後 **228秒で GUEST PANIC → STOP**、
> バックライトも落ちる。GPU読み出し/強制クリア/2層など**GPU操作系の
> 計装は全て不安定**（ハング or パニック）。実装可能な計装（`GPU RENDER`
> の clear/load/store）は残し、強制マゼンタは撤回。
> **USB を安定版 `6f9fbb0c`（CPU合成・カーソル表示）へ復元**。
> 描画側の黒は専用環境（GPUを止めない frame capture / シェーダ計装）が
> 必要。ブランチ `haswell-wip`（PR #113 凍結）。
>
> **2026-12-07 19:55 更新（フレーム/シェーダ計装：clear プローブとマゼンタ強制）**:
> 表示パスのクリア色を記録するプローブを追加。Boot 164で
> `GPU RENDER extent=1366x768 clear=false store=true clear=[0,0,0,0]`
> ＝表示パスは**クリアせずロード＋描画**（色は既定で無効）。
> 決定的テストとして表示パスを**強制マゼンタでクリア**（`render.rs` の
> `rendering()`）。Boot 165は252秒で `HASVK EXEC` のまま**ハング**し、
> 読み出し/present/Chooser 無し。強制クリアでGPU/ゲストが固まる。
> 結論: GPU読み出し（gather/2層）も強制クリアも**不安定でハング**。
> 反復起動での描画デバッグは実用限界。計装（`GPU RENDER`、max passの
> clear/load/store）は実装済み。ブランチ `haswell-wip`（PR #113 凍結）。
>
> **2026-12-07 18:15 更新（Boot 162：device-copy 回収もハング→パニック）**:
> `gather_display`（コピーエンジンでデバイスコピー→ステージング）を有効化。
> `SCANOUT gpu gather n=1..3 serial=5 pending` のまま**完了せず**、
> 278秒で GUEST PANIC → STELA STOPPED（--stop-on-crash）。
> `GPU DCP SURFACE nonzero=0` は依然。`GPU EXTENDED surface=5 copied=6
> current=true`。
> つまり GPU 読み出し/回収系はこの環境で**ハングする**（working image 読みは
> 完了するが黒、2層/device-copy 回収はハング）。表示側のGPU読み出しは
> 実用不可。CPU合成（Decline）が唯一安定で、カーソルは `6f9fbb0c` で表示。
> 描画側の黒は Metal→Vulkan エミュレーションの深部で、反復起動では
> 切り分け不能。専用のフレームキャプチャ/シェーダ計装が必要。
> ブランチ `haswell-wip`（PR #113 は凍結）。
>
> **2026-12-07 16:45 更新（Boot 161：surface ID は一致、描画自体が黒）**:
> DCPレイヤのIOSurface IDを記録。`GPU DCP SURFACE surface=5/4` と
> `GPU EXTENDED surface=5/4` が**一致**（A=B）。つまり表示面とエンコード面
> は同じで、取り違えではない。一方 Boot 160 の working image 読み出しは
> `nonblack=0`＝**レンダー先が黒**。よって残る問題は「ゲストの Metal
> 描画が Haswell 上で黒を出力」する描画側。
> `MESA-INTEL ... STORAGE_IMAGE ... NonReadable` も一部で再出現（SHADER_WRITE
> で全解消ではない）。`try_present_gpu` を有効化すると読み出しが黒く
> **カーソルも消える**ため、表示の観点では `6f9fbb0c`（CPU合成・カーソル表示）
> が良好。次の調査はゲスト描画（vertex/texture/descriptor）側。
>
> **2026-12-07 12:55 更新（不一致の機構：source も DART ページだった）**:
> `display_layers` は `Layer::planes(physical)` を使い、`physical` は
> DCP の `Pages::physical(iova)`（**DART 解決後の guest physical**）。
> つまり GPU 合成/CPU 合成の **source も destination も DART ページ**。
> ゲストの Metal が描いた **IOSurface（Metal import）の physical** とは
> 別ページなので、source を読んでもゼロ → 黒。
> `GPU DCP SURFACE nonzero=0` はこのため。
> 考えられる修正: display 合成の **source を、surface ID から引いた
> Metal import の実ページ**（TextureObject の import ranges）にし、
> destination は DART ページのまま GPU でコピー/合成する。これなら
> DART/IOMMU モデルを直さずに、描画結果を DCP ページへ移せる。
> global surface 修正により内部カーネルの生アドレスアクセスも使える。
> 次の実装候補:
> 1. `Device` が surface ID から import ranges（Metal import の guest
>    physical）を返す API を追加。
> 2. `compose_layers` で `layer.surface != 0` のとき source をその ranges
>    に差し替え（destination は従来の scanout/DART）。
> 3. GPU 合成を再有効化して検証（CPU合成はDART読みなので黒のまま）。
>
> **2026-12-07 12:40 更新（Boot 159：storage error解消、平面は依然ゼロ）**:
> `SHADER_WRITE`復活で `STORAGE_IMAGE ... NonReadable` は**0件**に。
> Language Chooser 起動、`presented_60s` は 2667→3348→3211（約55fps）。
> しかし `GPU DCP SURFACE ... nonzero=0/256` は**依然ゼロ**、CPU合成の
> 非黒は26点のみ。ビーチボール（ゲストはビジー）。
> つまり **storage書き込み自体は直ったが、エンコードが書く
> IOSurface（Metal import）の物理ページと、DCP DART が解決する
> physical が別**（`iova=0x0→physical=0x8a5ad8000` 等がゼロ）。
> 残る本丸は **IOSurface平面とDART/IPAの物理ページ不一致**。
> 次の調査: ゲストの dart-dispext0 が IOSurface の physical を指しているか、
> 我々の DART 解決モデルと Metal import のページを比較。
> ブランチは `haswell-wip`（PR #113 は凍結、以後 push しない）。
>
> **2026-12-07 21:35 更新（黒の直接原因：SHADER_WRITE除去を戻す）**:
> `metal/resource.rs::effective_usage` が描画ターゲットの
> `SHADER_WRITE`（Vulkan STORAGE）を**意図的に外していた**
> （binding table 節約のため）。Core Animation の compute パスは
> SHADER_WRITEを宣言せずに描画ターゲットへ書くため、storage view が
> 生成されず `storage_surface_state=0`（null）へ書き込みが捨てられ、
> メイン層が黒くなっていた。当該行を復活
> （`usage.with(SHADER_WRITE, format.contains(C::WRITE))`）。
> リスク: render target ごとに storage view が増え、240エントリの
> binding table を圧迫（超過するとパイプライン失敗）。ログで
> `MESA-INTEL ... STORAGE_IMAGE ...` の減少と、binding table 超過の
> 有無を確認。新ローダ `6f9fbb0c...`（84,934,656 B）。
>
> **2026-12-07 21:15 更新（Boot 158：グローバルサーフェス動作、カーソル出現）**:
> `HASVK DEV global surface offset=64`。global→SSBO 経路で**GPUフォールト
> なし**。約900秒で**黒画面＋マウスカーソル**（CPU合成がカーソル層を表示）。
> ただしメイン `&b38` 層は黒のまま、`presented_60s` は 3→0（WindowServer
> がほぼpresentせず、PerfPowerServices 再起動）。`SCANOUT present` は
> 944秒に2回（nonblack=0→10の灰色）のみ。
> 残る顕著なエラー: `MESA-INTEL: error: Bound a image to a descriptor
> where the descriptor does not have NonReadable set and the image does not
> have a corresponding SPIR-V format enum.`（
> `genX_cmd_buffer.c:2305`、`STORAGE_IMAGE` の `surface_state.offset==0`）。
> これは**ゲストのストレージイメージ（&b38等）の surface state が0**で、
> 画像書き込みが届かない可能性が高い＝メイン層が黒い次の原因。
> 次の調査対象: 画像生成の usage/format（format-free storage）と
> `storage_surface_state` の生成条件。USBは`49dac5b0`。
>
> **2026-12-07 10:50 更新（実装：Gen7.5 グローバルサーフェス＋global→SSBO）**:
> 設計どおり実装し、Mesa をビルド成功（patch `0070-global-ppgtt-surface.patch`）。
> - `anv_device.c`: base=0・range=0x7fffffff・STORAGE の
>   `global_surface_state` を確保（`HASVK DEV global surface offset=...`）。
> - `anv_private.h`: `ANV_DESCRIPTOR_SET_GLOBAL` と field。
> - `genX_cmd_buffer.c::emit_binding_table`: GLOBAL の BTI を
>   `global_surface_state.offset` に。
> - `anv_nir_apply_pipeline_layout.c`: Gen7.5 で **BTI を1つ予約**し、
>   `nir_load_global`/`store_global`/global atomic を
>   `nir_load_ssbo`/`store_ssbo`（`bti`, 低32bit offset）へ書き換える
>   `stela_lower_global_to_ssbo` を追加（ELK 変更不要。`load_ssbo` の
>   非A64 untyped surface 経路がそのまま使える）。
> - ブート側: `try_present_gpu` を **Decline** にし、CPU合成で
>   （エンコードが書いた）DART平面を読む検証に切替。
> これで**ゲストの buffer/argument buffer** と**内部カーネル**の生
> アドレスアクセスが一括で動く見込み。次の起動で UI が出るか確認。
> USB は `89457272` のまま（要差し替え）。
>
> **2026-12-07 10:45 更新（深掘り：グローバルサーフェス実装の具体設計）**:
> ANV hasvk の BTI/サーフェス状態の実装を調査。**BTI 0 を予約して
> base=0 のグローバルサーフェスを常時張る**のが最小で整合的。
> 具体手順（ファイル・関数・定数）:
> 1. `anv_private.h`:
>    - `struct anv_device` に `struct anv_state global_surface_state;` 追加。
>    - `#define ANV_DESCRIPTOR_SET_GLOBAL (UINT8_MAX - 6)`（NULL=-5,
>      PUSH=-4, DESCRIPTORS=-3, WORK_GROUPS=-2, SHADER_CONST=-1,
>      COLOR=MAX の空き）。
> 2. `anv_device.c`（デバイス初期化、`null_surface_state` の直後）:
>    `global_surface_state` を surface_state_pool から確保し
>    `anv_fill_buffer_surface_state(device, st, ISL_FORMAT_R32_UINT,
>    ISL_SWIZZLE_IDENTITY, ISL_SURF_USAGE_STORAGE_BIT,
>    {.bo=NULL,.offset=0}, 0x7fffffff, 4)`。
>    （base 0 ＝ PPGTT 全体、size 2GiB-1。softpin で常駐）
> 3. `anv_nir_apply_pipeline_layout.c`: レイアウト計算の**前**に
>    `map->surface_count = 1; map->surface_to_descriptor[0].set =
>    ANV_DESCRIPTOR_SET_GLOBAL;`。以後の実バインディングは BTI 1.. に
>    割り当て（合計 ≤ MAX_BINDING_TABLE_SIZE=240）。
> 4. `genX_cmd_buffer.c::emit_binding_table`: `case
>    ANV_DESCRIPTOR_SET_GLOBAL:` で
>    `bt_map[s] = device->global_surface_state.offset + state_offset;`。
> 5. `elk_fs_nir.cpp::fs_nir_emit_global`（`load_global`/`store_global`）:
>    `devinfo->ver < 8` なら、`nir_intrinsic_load_ssbo`/`store_ssbo` の
>    非A64分岐をテンプレートに、
>    `SURFACE_LOGICAL_SRC_SURFACE = elk_imm_ud(0)`（BTI 0）,
>    `ADDRESS = アドレスの低32bit`, で
>    `ELK_SHADER_OPCODE_UNTYPED_SURFACE_READ/WRITE_LOGICAL` を発行。
>    `assert(ver>=8)` の A64 分岐を `ver<8` 分岐に置換。
> 6. アドレスは 31bit PPGTT（<2GiB）なので 32bit に収まる。範囲チェックを
>    付ける。`load_global_constant` は `load_constant`（UBO）経由なので
>    まず不要。global atomic は後回し。
> これで**ゲストの device pointer/argument buffer** と**内部カーネル**の
> 両方が、既存の storage-image と同じ untyped surface 経路で動く。
> リスク: BTI 0 予約の副作用、サーフェスサイズ上限、RAWフォーマットの
> untyped read/write 可否。実装は次段。USBは`89457272`（実験版）。
>
> **2026-12-07 10:05 更新（実装方針：Gen7.5の32bitグローバルサーフェス）**:
> ELKの`nir_intrinsic_load_global`/`store_global`は`assert(devinfo->ver >= 8)`
> で、Gen7.5ではA64メッセージ（存在しない）を出すため実質no-op。一方、
> 非A64の**untyped surface read/write**（SSBOが使う
> `ELK_SHADER_OPCODE_UNTYPED_SURFACE_READ/WRITE_LOGICAL`）はGen7.5で動く。
> softpin/31bit PPGTTと`LOW_HEAP_MAX_ADDRESS=2GiB-1`の既存パッチ群は、
> まさにこの「32bitオフセットでグローバル空間を舐める」前提を整えている。
> 実装（本命・ドライバ側）:
> 1. ANV: **base=0・RAW・最大サイズのグローバルサーフェス状態**を1つ作り、
>    固定BTI（例: 予約インデックス）で全パイプラインのbinding tableに張る。
> 2. ELK `elk_fs_nir.cpp`: `ver < 8` の `load_global`/`store_global`
>    （およびglobal atomic）を、**低32bitアドレス**をオフセットにした
>    `UNTYPED_SURFACE_READ/WRITE_LOGICAL`（surface=グローバルBTI）へ下ろす。
>    `assert(ver>=8)`のA64分岐をGen7.5分岐に置換。
> 3. アドレスは<2GiB（31bit PPGTT）なので32bitに収まる。範囲チェック。
> 4. `nir_lower_global_access`相当の整合（無い場合）と、内部カーネル
>    （compose/store/load_texels）も同じ経路で動くことを確認。
> これが通れば、ゲストのargument buffer/device pointerも内部カーネルも
> 一括で動く可能性が高い（SSBOコンパイラ移植より小さく、汎用）。
> USBは`89457272`（2層・ハング版）。安定は`ee61b61c`。
>
> **2026-12-07 09:35 更新（調査結論：ゲストのbuffer address経路が本丸）**:
> Boot 157（2層読み出し）は `serial=5 pending` のまま完了せず停止。
> 単層は完了・全黒。重要なのは、`anv_GetBufferDeviceAddress`が
> `anv_address_physical`（有効なGTT VA）を返す一方、Gen7.5は
> `has_a64_buffer_access=false` で**シェーダの64bit global access
> (nir_load_global/store_global)が使えない**こと。ゲストMetalの
> 頂点/インデックス/argument buffer参照は`gpuAddress`からの
> `load_global`で行われ、これがGen7.5で無効 → **描画が実質no-opで黒**。
> 内部カーネルだけでなく**ゲストシェーダ**も同じ制約。
> 既存の`Emulations::BUFFER_ADDRESSES`は admission を通すだけで、
> **ランタイム（load_global→SSBO/descriptor lowering）は未実装**。
> これが黒画面の最上位原因。
> 必要作業（本格移植）:
> 1. `gpuAddress`に**合成トークン**（buffer descriptor index + offset）を
>    載せ、引数テーブルの`BUFFER_ADDRESSES`に書く。
> 2. `metal_compiler.c`で`load_global/store_global(table+const)`を
>    `load_ssbo/store_ssbo(descriptor, offset)`へlowering
>    （`stela_metal_buffer_reads`が既に同パターンを解析している）。
> 3. バッファをSSBOディスクリプタとしてヒープにbind（サイズで境界）。
> 4. 内部カーネルも同様にSSBO化（compose/store/load_texels）。
> 5. 妥当性検証（頂点/インデックスの描画から）。
> USBは`89457272`（2層・ハング版）が入ったまま。安定は`ee61b61c`。
>
> **2026-12-06 09:35 更新（方針1：SSBO/descriptor 移植の作業計画）**:
> Haswellは`bufferDeviceAddress`非対応で、内部カーネルの
> `nir_load_global/store_global`（compose, store/load_texels）が全てno-op。
> descriptor/SSBO方式へ移植する。最小で効果が大きい順：
> 1. **plane の linear image に SHADER_WRITE を付与**する
>    （`resource::two_plane_texture` の usage。現在 SHADER_READ|RENDER_TARGET）。
> 2. `TexelArguments` に **plane の storage image id**（color/alpha）を追加し、
>    ホスト側 `plane_conversion`/`staged_conversion` で `texture.image`/
>    `second_plane` の storage view を渡す。
> 3. `load_texels`（エンコード）の `nir_store_global(buffer/alpha/copy/...)`
>    を `nir_image_deref_store`（plane/device-copy の storage image）へ置換。
>    `store_texels`（デコード）の `nir_load_global` も `image_load` へ。
> 4. device copy も同様に linear storage image 化（copy ターゲット）。
> 5. compose は CPU合成で代替できるので後回し（エンコードが直れば
>    DART平面に内容が入り、既存CPU合成＋GopScanoutで表示できる）。
> 6. ゲストのbindless/argument-buffer（`BUFFER_ADDRESSES`エミュレーション）
>    のランタイムが未実装なら、WindowServerの合成自体が黒い可能性もあり、
>    その場合はそちらの移植も必要（より大規模）。
> 着手は次回。USBは`ee61b61c`のまま。
>
> **2026-12-06 09:25 更新（Boot 155：working image回収も黒）**:
> Boot 155（`ee61b61c`）は706秒動作、Chooser維持。`GPU READ staging`が出て
> `SCANOUT gpu read ... bpr=10928 height=768 nonblack=0`（bpr=1366*8で
> 行は正しい）。つまり**working image のレンダリング層も全黒**。
> 原因候補: (a) 選択した working image／配列レイヤが描画対象と違う、
> (b) ゲストのレンダーパス自体が Haswell 上で可視内容を書けていない
> （BDA欠如の影響が描画側にも及ぶ）、(c) Chooserが実際に暗い画面。
> 回収・CPU変換の配管は完成しており、供給元が直れば表示できる状態。
> これ以上の当てずっぽうは非効率。USBは`ee61b61c`のまま。
>
> **2026-12-06 08:00 更新（working image を直接回収してCPU変換）**:
> `&b38`エンコード（load_texels＝生アドレス）がHaswellでno-opと確定した
> ため、エンコードを経由せず **レンダリング済みの working image
> （half-float）を CopyImageToBuffer で回収**する方式に変更。
> - `Device::display_image(surface)`：working image・descriptor・
>   base_layer・extent（`extended_planes.rs`、エンコード済みコピーで
>   テクスチャを特定）
> - `Device::read_display_image`：`pixel_format=Rgba16Float` の
>   `BlitTexture` を `copy_texture_to_buffer`（コピーエンジン）で
>   ステージングへ。ステージングはBGRAの2.25倍（texel 8B）
> - `SharedService::read_display_image`
> - ブート`flush`：`half_to_f32`（libm不要のビット変換）で
>   Rgba16Float→BGRA（非sRGBの`&b38`なので線形clamp×255）
> - importバッファに`TRANSFER_SRC|DST`を付与
> 新ローダ SHA-256
> `ee61b61c1b012ad332cd73f32c8f1ab1aed78dda671248968719e3f39a9811fc`
> （84,938,752 B）、`setup.json`は`stela_version=ee61b61c1b012ad3`。
> 旧`ae77c351`は`target/BOOTX64.EFI.ae77c351.bak`に退避。
>
> **2026-12-06 07:35 更新（根本原因の最終確認：&b38エンコードも生アドレス）**:
> Boot 154（`ae77c351`）でも回収は `bpr=5472 nonblack=0`（全黒）。
> `metal_abi.c` を確認したところ、`load_texels`（エンコード：working
> image→plane/device copy）と `store_texels`（デコード：plane→working
> image）はどちらも `nir_load_global`/`store_global` の**生アドレス**。
> `load_texels` が `t.buffer`（device copy / guest plane）へ
> `nir_store_global` する部分が Haswell では no-op。つまり**レンダリング
> 結果が working image から IOSurface 平面/デバイスコピーへ書き出されない**。
> `direct` も `copied` も最終的にこのカーネルを通るため、平面は常に黒。
> カーソル(BGRA)が別経路で出ていたのはこのため。表示側の工夫（合成・
> 回収）では、存在しない内容は取り出せない。**唯一の本質的修正は、
> 内部カーネル（store/load_texels, compose 等）を descriptor/SSBO
> アドレス方式へ移植すること**（`BUFFER_ADDRESSES` エミュレーションの
> ランタイム実装）。それ以外（working image を CopyImageToBuffer で
> 直接回収してCPUデコード）は別途大掛かり。USBは`ae77c351`のまま。
>
> **2026-12-06 05:25 更新（エンコードしたコピーを追跡）**: Boot 153 は
> 208秒でSPTM内の早期パニック（コールド起動の別件、表示前で判定不能）。
> Boot 152の「回収したコピーが黒・`bpr`不一致」を受け、`pass_times`に
> **エンコードが実際に書いた`PlaneCopy`の色面アドレス**をsurfaceごとに
> 記録（`note_encode(surface, copy_color, ...)` + `encoded_copy`）。
> `display_copy`は「surfaceの最後のエンコードが書いたコピー」だけを
> 選ぶようにした。同一IOSurface上の複数テクスチャの取り違えを排除。
> 新ローダ SHA-256
> `ae77c351d666d2ddcc00e7d511e462dc1eac8aaa1207aaab8126d3698266dbbb`
> （84,936,192 B）、`setup.json`は`stela_version=ae77c351d666d2dd`。
> 旧`78bf5cc4`は`target/BOOTX64.EFI.78bf5cc4.bak`に退避。
>
> **2026-12-06 00:55 更新（Boot 152：回収結果は全黒、bpr不一致の手掛かり）**:
> Boot 152（`78bf5cc4`、コピーエンジン回収）は625秒動作、Chooser維持。
> `GPU GATHER staging bytes=6295552`、`SCANOUT gpu gather ... bpr=5472
> height=768 nonblack=0`＝**回収した色面は全黒**。コピーエンジン自体は
> 動作（serial完了・CPU読取可）。一方`GPU EXTENDED`の同一surfaceの
> エンコードは`color_bpr=5504`で、回収したコピーは`bpr=5472`と**不一致**。
> 同一IOSurfaceに複数テクスチャ/コピーがあり、`surface_copy`/
> `display_copy`が**エンコードが書いたコピーとは別のコピー**を選んで
> いる可能性が高い（これなら元の`surface_copy`合成が黒かったことも
> 説明できる）。次の手掛かり：`note_encode`時にsurfaceごとの実際の
> `PlaneCopy`（色面アドレス/bpr）を記録し、`display_copy`/`surface_copy`
> がそれを選ぶようにする。または`SCANOUT present`(CPU)のDART面は
> 非黒10/66048（灰色）なので、DART面を回収する案も併検討。
> USBは`78bf5cc4`のまま。
>
> **2026-12-05 22:45 更新（方式転換：コピーエンジン回収＋CPUデコード）**:
> HaswellにBDAが無く生アドレスcomposeが無効と確定したため、GPU合成を
> やめ「コピーエンジン回収＋CPUデコード」に転換。ゲストの`&b38`面は
> エンコード時にコピーエンジンでデバイスコピーへ書かれているので、
> - `Device::display_copy(surface)`：デバイスコピーのバッファ・色面
>   オフセット・bytes_per_row・高さを返す（`extended_planes.rs`）
> - `Device::gather_display(scanout, frame)`：コピーエンジンで色面を
>   インポート済みステージングへコピー（`device/display.rs`）
> - `SharedService::gather_display`（`service/shared/display.rs`）
> - ブート側`compose_framebuffer`は`gather_display`を呼び、`flush`で
>   `stela_soc::scanout::xr10_row`（public化）を使い`&b38`→BGRAへ
>   CPUデコードしてファームウェアFBへ。ステージングは色面のパディング
>   分を含めBGRAの1.5倍を確保。カーソル層は未対応（まずメイン面）。
> 新ローダ SHA-256
> `78bf5cc48d80b5d970708e60ab841224a663e563f7f04d09a5342d9ae1eb4a35`
> （84,936,192 B）、`setup.json`は`stela_version=78bf5cc48d80b5d9`。
> 旧`6746df93`は`target/BOOTX64.EFI.6746df93.bak`に退避。
>
> **2026-12-05 21:55 更新（根本原因確定：HaswellにbufferDeviceAddress無し）**:
> Boot 151（`6746df93`、ネイティブをsentinelでシード）でも
> `whole=2064/2064 [90,90,90,90]`＝**合成カーネルはネイティブにも一切
> 書いていない**。原因はドライバの生アドレス前提。Haswell(Gen7.5)は
> `hasvk/anv_device.c:1809` で `has_a64_buffer_access = (ver >= 8)`＝false、
> よって `bufferDeviceAddress` 機能が無く、`vkGetBufferDeviceAddress` が
> 実アドレスを返さない。内部カーネル（`metal_abi.c` の compose など）は
> `nir_load_global/store_global` の生アドレスで書くため、Haswellでは
> **no-op**。`BUFFER_ADDRESSES` エミュレーション（`metal/intel.rs`
> `HASWELL_EMULATIONS`）はゲストMetal向けのbuffer+offset変換のみで、
> 内部カーネルのランタイム経路は未実装（ソースのコメント通り
> 「still need their runtime paths」）。これがGPU合成が黒い根本原因。
> `direct=0`でテクセルカーネルも回避されていたため露見しなかった。
> 解決には compose を **descriptor(SSBO) バインド方式**へ書き換える
> 必要がある（大きめ）。代替はCPU合成＋DART/IPAミスマッチ修正。
>
> **2026-12-05 21:45 更新（Boot 150＋ネイティブシード）**: Boot 150
> （`a0045b11`、ネイティブ合成）は約340秒動作、Language Chooser 起動、
> しかし `whole=0/2064`＝センチネルは消えた（コピーエンジンは動作）が
> 合成結果は黒。カーソルも出ない（＝合成がピクセルを書けていない）。
> ネイティブバッファがゼロ初期化で「書いていない」のか「黒を書いた」のか
> 未確定のため、毎フレーム合成前に**import（CPUが0x5aで埋めた）→ネイティブ**
> をコピーエンジンでシードするようにした。次回:
> - `whole=2064/2064`＋`[90,90,90,90]` → 合成カーネルがネイティブに
>   書いていない（ディスパッチ/パイプライン側）
> - `whole=0` → カーネルは書いているが入力（デバイスコピー/レイヤー）が黒
> 新ローダ SHA-256
> `6746df93906cd1697d05f923938b311d4fdcbb5bcd08e27eb6640d57a559120b`
> （84,935,680 B）、`setup.json`は`stela_version=6746df93906cd169`。
> 旧`a0045b11`は`target/BOOTX64.EFI.a0045b11.bak`に退避。
>
> **2026-12-05 21:25 更新（ネイティブ合成＋コピーエンジン転送を実装）**:
> Boot 149で「シェーダの書き込みがimportしたdma-bufに届かない」と判明した
> ため、`metal/device/display.rs`で**ネイティブ合成**を実装。
> `import_scanout`がimportバッファに加えて**DEVICE_LOCALのネイティブ
> バッファ**（`SHADER_DEVICE_ADDRESS|STORAGE|TRANSFER_SRC/DST`）を確保し、
> 合成カーネルはネイティブへ書く。同じコマンドバッファ内で合成直後に
> `copy_buffer`（コピーエンジン）でネイティブ→importバッファへ
> ダメージ行を転送し、CPUはimportバッファを読む。ネイティブ確保に失敗
> した場合のみ従来どおりimportへ直接合成。`ScanoutBuffer`に`native:
> Option<(Memory, Buffer)>`を追加し、`release_scanout`で解放。
> センチネル（0x5a）は残してあるので、次回`whole=`が0x5aから変化すれば
> コピーエンジン転送も成功。新ローダ SHA-256
> `a0045b1149dd6fbf4bd55c6686ea7b05131d4f86d9a18f28c2e978b4940c4329`
> （84,935,168 B）、`setup.json`は`stela_version=a0045b1149dd6fbf`。
> 旧`21f56c3e`は`target/BOOTX64.EFI.21f56c3e.bak`に退避。
>
> **2026-12-05 20:48 更新（Boot 149：センチネル決着＝カーネルが書いていない）**:
> Boot 149（`21f56c3e`）の全画面flushは
> `whole=2064/2064 whole_first=Some((0,0,[90,90,90,90]))`＝**0x5aの
> センチネルがそのまま残存**。つまり **GPU合成カーネルはステージングへ
> 一切書いていない**（黒を書いているのではなく、書き込みが届かない）。
> `GPU EXTENDED`は `copied=6/6294528 encode_conversions=1 encode_zero=0`
> で、デバイスコピーへのエンコード（コピーエンジン）は動作。よって
> 「シェーダのstorage/global書き込みが *importした*dma-bufメモリには
> 届かないが、コピーエンジンの書き込みは届く」可能性が高い。
> またこの起動も約306秒でi915コンテキストリセット（デバイスコピー
> 合成時のハング）。次の方針候補:
> 1. 合成先を**ネイティブなデバイスバッファ**にし、合成後に
>    コピーエンジンでCPU可読ステージングへ転送する（本命）。
> 2. importのVA/メモリタイプを調べる（GPU VA・memory typeのログ）。
> 3. 安定重視ならGPU合成を諦めCPU合成へ戻す（カーソルは復活、
>    ただしメイン層はDARTミスマッチで黒のまま）。
>
> **2026-12-05 20:38 更新（Boot 148：アルファ修正後も黒、センチネル投入）**:
> Boot 148（`e025fa1d`、最下層を不透明化）は**1530秒安定**（ハング無し）、
> Language Chooser は990秒に起動。しかし全画面合成後も
> `whole=0/2064`＝ステージングが全ゼロのまま。アルファ修正は効かず。
> ゼロ初期化バッファでは「黒を書いた」と「何も書いていない」を区別
> できないため、合成バッファをCPUで`0x5a`のセンチネルで埋めてから
> 合成するようにした。次の起動で
> - `whole`が高い（例2064）＋`whole_first≈[90,90,90,90]` → カーネルが
>   書いていない（アドレス/インポート/キュー側の問題）
> - `whole=0` → カーネルは黒を書いている（入力が黒）
> と切り分けられる。新ローダ SHA-256
> `21f56c3ec59371f490ca1f861445b1026f673e2d14000fb30001a7f836b3103f`
> （84,933,632 B）、`setup.json`は`stela_version=21f56c3ec59371f4`。
> 旧`e025fa1d`は`target/BOOTX64.EFI.e025fa1d.bak`に退避。
>
> **2026-12-05 19:58 更新（黒の原因＝アルファ面、カーネル修正）**: Boot
> 147（`e398eaff`、デバイスコピー＋全画面採取）で決定的なデータ。
> 全画面合成後のステージングは
> `SCANOUT gpu flush rows=0..768 ... whole=0/2064`＝**全画面が完全に黒**。
> 原因は`metal_abi.c`の合成カーネルが最下層の**アルファ面**で
> ブレンドしていたこと。CPU合成（`stela-soc/scanout.rs`）は
> 「GPUがアルファ面を書かない2プレーン面は完全透明としてデスクトップを
> 黒くするので、最下層は色面を不透明として扱う」と明記しており、
> GPUカーネルだけがその処理を欠いていた。`metal_abi.c`で最下層
> （i==0）のアルファを255に固定し、CPUと同じ「黒地の上では色面を
> 不透明に」合成するよう修正。※Boot 145/147（デバイスコピー）は
> 約300秒でi915コンテキストリセット、Boot 146（in-place）は451秒以上
> 安定＝デバイスコピー読み出しとハングの相関あり。新ローダ SHA-256
> `e025fa1d14980fdcd0ebe5a728e310944b475c497c28149d33ce0e42cee6b434`
> （84,933,632 B）、`setup.json`は`stela_version=e025fa1d14980fdc`。
> 旧`e398eaff`は`target/BOOTX64.EFI.e398eaff.bak`に退避。
>
> **2026-12-05 19:38 更新（Boot 146 の結果とデバイスコピーへ戻す）**:
> Boot 146（`04b026b9`、in-place合成）は**ハングせず451秒以上動作**、
> `presented_60s=3089`、Language Chooser は起動し続けた。しかし
> `SCANOUT gpu flush ... nonblack=0`（採取した0..128行）で画面は黒。
> damageは序盤のみ全画面`0..768`（87回、〜310s）、以降ほぼ`0..128`
> （カーソル/メニューバー）で、全画面の合成結果を採取できていなかった。
> CPU合成のDARTビューは主層がほぼ黒（カーソルのみ非黒）なので、
> **DART/IPAとMetalのCPUマッピングは別ページ**という結論は維持。
> 今回はデバイスコピー（`display_layers(..., device_copies=true)`）へ
> 戻し、`flush`で**ステージング全画面を疎に採取**して
> `whole=非黒/採取 first=`を記録するようにした。全画面合成の結果が
> 非黒ならコピーアウト経路、黒ならデバイスコピーの中身が問題、と
> 切り分けられる。新ローダ SHA-256
> `e398eaff69b7f55d1f84acaa6f7c43801ddbf28384b80b0d41dbba816fd9e869`
> （84,933,632 B）、`setup.json`は`stela_version=e398eaff69b7f55d`。
> 旧`04b026b9`は`target/BOOTX64.EFI.04b026b9.bak`に退避。
>
> **2026-12-05 18:58 更新（Boot 145の結果とin-place合成）**: Boot 145
> （`bbfe837a`）でステージング合成が動作。`GPU COMPOSE staging` /
> `GPU COMPOSE committed` が出て、290秒で **Language Chooser が起動**、
> `presented_60s=9`。しかし画面は黒のまま（298秒でi915 `context reset
> due to GPU hang` → ゲストパニック）。CPU合成は231秒に非黒
> （gray 70,70,70）、298秒に非黒（orange 191,126,31）を出しており、
> GPU合成だけが黒だった可能性が高い。原因は`compose_layers`が
> **デバイスコピー（surface_copy）** から合成していたこと。デバイス
> コピーは遅延/空のことがある。GopScanout側は`display_layers(...,
> device_copies=false)`で**ゲストのプレーンをin-placeで読む**（CPU
> 合成と同じページ）ように変更。`SCANOUT gpu flush n=... nonblack=...`
> 診断を追加。新ローダ SHA-256
> `04b026b920e369bdbb0b750ac7e93471c290ea6a72af7d1b98888e29a189c8d5`
> （84,932,608 B）、`setup.json`は`stela_version=04b026b920e369bd`。
> 旧`bbfe837a`は`target/BOOTX64.EFI.bbfe837a.bak`に退避。
>
> **2026-12-05 18:30 更新（ステージング方式）**: ファームウェアFB（stolen
> memory）をGPU合成のターゲットにする方式はBoot 144でハングしたため撤回。
> 代わりに通常のシステムRAM上にステージングバッファ（4,196,352 B +
> ページ端数）を`DRIVER_PAGES.allocate`で確保し、`client::export`→
> `share_scanouts`でGPUにインポート。GPUは`compose_display`で
> **デバイスコピーからステージングへ合成**し、その完了を
> `display_composed`で確認した`GopScanout::flush`がCPUで
> ファームウェアFBへ行コピーする。`try_present_gpu`は`Taken`を返し、
> CPU合成経路をバイパス。合成状態は`GopScanout`が保持（`Staged`の
> グローバルロック中にサービスを呼ばない）。新しいローダ SHA-256
> `bbfe837a8e6aefb24f9e994a26525cd6fb81852c5adf62cddabe3c2fc61b01df`
> （84,931,584 B）、`setup.json`は`stela_version=bbfe837a8e6aefb2`。
> 旧`9273065d`は`target/BOOTX64.EFI.9273065d.bak`に退避。
>
> **2026-12-05 17:05 更新**: Boot 143（`748c87eb`、GPU合成接続版）は216秒に
> `framebuffer reads of an attachment without a raw texel view or copy` で
> WindowServerのcommitが失敗し、Chooser手前で停止。`render.rs` の
> その拒否チェックを外し、framebuffer readがnullディスクリプタ（ゼロ）を
> 読んでも描画を続けるようにした。プログラマブルブレンディングの背景は
> 失われるが、デスクトップ描画とGPU合成の検証はできる。新しいローダ
> SHA-256 `9273065d2f6e4af490aa330490166d0932452f6319ad826d43a718e566ed7fc5`
> （84,928,512 B）、`setup.json` は `stela_version=9273065d2f6e4af4`。
> 旧 `748c87eb` は `target/BOOTX64.EFI.748c87eb.bak` に退避。
>
> **2026-12-05 16:30 更新**: 既存のGPU合成を `GopScanout` に接続した。
> `GopScanout::try_present_gpu` が
> 1. ファームウェアFB（physmap再配置済み `base`）を `client::export` でdma-buf化
> 2. `shared().share_scanouts(&[(fd, bytes)])` で `DisplayTarget` を取得
> 3. DCPレイヤー（`surface` ID付き）から `DisplayFrame` を作り
> 4. `compose_display(&target, 0, &frame)` で**GPUがデバイスコピーから
>    ファームウェアFBへ直接合成**
> する。成功で `GpuPresent::Taken`（CPUコピー経路をバイパス）、失敗時は
> 従来のCPU合成へDeclined。`device_planes` のデバイスコピー（`copy=true`）が
> 前提。新しいローダ SHA-256
> `748c87ebde9d032d13a4664e97f865a4e16e8cdedab522948e1127f903971b26`
> （84,929,536 B）、`setup.json` は `stela_version=748c87ebde9d032d`。
> 旧 `07ac8a13` は `target/BOOTX64.EFI.07ac8a13.bak` に退避。
>
> **2026-12-05 15:40 更新**: `stambha` に既存の同種実装を発見。
> `metal/device/display.rs` の `DisplayLayer.surface` / `surface_copy` /
> `compose_layers` が、Xr10A8の2プレーン層を **IOSurface IDからGPU内の
> デバイスコピーで合成**する。`display/composition.rs` の `Composition` は
> それを `KmsScanout::try_present_gpu` で使うが、`GopScanout` はDeclined。
> ただし `device_planes` が `has_unified_memory` で早期returnするため
> 統合GPUでは `PlaneCopy` が無く、`surface_copy` もstaged encodeも使えない。
> そこで統合GPUでも**描画される2プレーン面にはデバイスコピーを作る**よう
> 変更（CPUコピーの `DISPLAY_PIXELS` 実験は撤回）。エンコードが
> デバイスコピー→コピーエンジンでゲストプレーンへ書かれ、DCPが見える
> ほか、GPU合成の `surface_copy` も使える。新しいローダ SHA-256
> `07ac8a138001521c6cf9438a2e2ab8d1e820b003a17ea765575a88b8fd8e7ae8`
> （84,930,560 B）、`setup.json` は `stela_version=07ac8a138001521c`。
> 旧 `850226cf` は `target/BOOTX64.EFI.850226cf.bak` に退避。
>
> **2026-12-05 15:20 更新**: Boot 140（`97dc2e28`、&b38拒否）はWindowServerが
> フォールバックせず `two-plane extended-range render targets` で失敗し
> 240秒で停止。拒否を撤回し（`1febf800`相当に戻す）、DCPが解決した
> `physical`（ゲストIPA）を **`host::guest_runs` でホスト物理へ変換して読む**
> 診断を追加。`GPU DCP SURFACE ... 0x0:word 0x100000:word ...` を出す。
> ホスト側が非ゼロでDCP側がゼロなら、DCPの `Memory` がアドレス空間を
> 間違えている。新しいローダ SHA-256
> `850226cf9481ee3264c8575b298b6d8bc3cfc39400107fb0f9a782bcdd66e559`
> （84,931,584 B）、`setup.json` は `stela_version=850226cf9481ee32`。
> 旧 `97dc2e28` は `target/BOOTX64.EFI.97dc2e28.bak` に退避。
>
> **2026-12-05 14:30 更新**: Boot 139（`1febf800`）は統合GPUのため
> `copy=false`（`device_planes` が `has_unified_memory` でNone）でstaged不可、
> 直接in-place書きのみ。`buffer_imported=true` でもDCPは `nonzero=0`。
> メインの `&b38`（ロスレス圧縮2プレーン）と、正常に表示されるカーソルの
> BGRAの差が最後の手がかり。`new_buffer_texture` で
> **RENDER_TARGETの2プレーンextendedテクスチャを拒否**し、WindowServerを
> BGRAドローアブルへフォールバックさせる実験版を作成。新しいローダ SHA-256
> `97dc2e28fa53fa28c34d321f007cd622066a6dc40e705f7de1a518a67a944cf5`
> （84,930,560 B）、`setup.json` は `stela_version=97dc2e28fa53fa28`。
> 旧 `1febf800` は `target/BOOTX64.EFI.1febf800.bak` に退避。
>
> **2026-12-05 13:55 更新**: Boot 138（`7967c522`）で
> `buffer_imported=true buffer_bytes=5414912`。IOSurfaceテクスチャのバッファは
> ゲストのインポートメモリで、サイズもDCPのallocationと一致。GPUは
> `direct=368/194M` でエンコードしているのにDCP側は `nonzero=0/256`。
> 残るは「直接テクセル書き込みがCPU/DCPから見えない（コヒーレンシ）」か
> 「インポートがコピー」。直接書きをやめて**staged経路（デバイスコピー→
> コピーエンジンでプレーンへ）**に戻し、`copy=` の有無も
> `GPU EXTENDED` に追加した。stagedはコピーエンジン経由なので
> コヒーレントな書き込みになる見込み。新しいローダ SHA-256
> `1febf80057fda24a1e05d9586db0f645822e2bc626e56df98cdfeebe43b16b5a`
> （84,930,560 B）、`setup.json` は `stela_version=1febf80057fda24a`。
> 旧 `7967c522` は `target/BOOTX64.EFI.7967c522.bak` に退避。
>
> **2026-12-05 13:10 更新**: Boot 137（`be6c6d4d`）でメイン層を16×16グリッドで
> 読むと **`nonzero=0/256`**、色プレーンは全ゼロ。GPUは `color=0x71fb1000` に
> `direct=1/1049088` でエンコードしているのに、DCPが読むIOSurface
> （IPA `0x89c634000` 等）はゼロ。つまり**GPUの描画先とIOMFBがスキャンする
> IOSurfaceが別メモリ**。IOSurfaceテクスチャのバッファがゲストのインポート
> メモリか、デバイス自前の確保かを知るため `BufferObject.imported` を追加し、
> `GPU EXTENDED` に `buffer_imported/buffer_bytes` を出した。
> 新しいローダ SHA-256
> `7967c5225772c6ce7cdd751a5af6f57f0f22e738139044420076658b1a5c5517`
> （84,928,000 B）、`setup.json` は `stela_version=7967c5225772c6ce`。
> 旧 `be6c6d4d` は `target/BOOTX64.EFI.be6c6d4d.bak` に退避。
>
> **2026-12-05 10:40 更新**: Boot 136（`5ccd8a6a`）の `GPU DCP SURFACE` は
> `iova=0x28000 physical=0x8b8448000 reached=true word=0x00000000`。
> GPUは `color=0x71fb1000` に書いており、DCPの解決先は高位アドレスで
> 直接比較できない（GPU VA と DART後IPA）。先頭ワード0は左上が黒いだけの
> 可能性もあるため、メイン層の色プレーンを16×16グリッドで読み、
> `nonzero=N/256` を出すようにした（`be6c6d4d`）。これでプレーン自体が
> ゼロか、内容はあるのにCPU合成が黒くしているかを確定する。
> 新しいローダ SHA-256
> `be6c6d4d320f0e8aada62b7758e488d44466ff09996c302ba6d3cd481eba2ac4`
> （84,927,488 B）、`setup.json` は `stela_version=be6c6d4d320f0e8a`。
> 旧 `5ccd8a6a` は `target/BOOTX64.EFI.5ccd8a6a.bak` に退避。
>
> **2026-12-05 10:05 更新**: Boot 135（`6e7ca053`）でメイン画面(surface=5/4/7)が
> `direct=2→54→198→296` と**エンコードされるようになった**（`encode_stores=true`、
> `encode_conversions=1`）。しかし `kept_nonblack=0` のまま。GPUは
> `color=0x71fb1000 alpha=0x723c9000` に書いており、DCPは `iova=0x14000` を読む。
> 次にDCP側で `iova→physical` と先頭ワードを記録する診断を追加。
> `GPU DCP SURFACE iova=... physical=... reached=... word=...` を出す。
> 新しいローダ SHA-256
> `5ccd8a6a121da2b554b3c5438199f23d423701aeaf6eefd2f8bbeec8063941af`
> （84,926,464 B）、`setup.json` は `stela_version=5ccd8a6a121da2b5`。
> 旧 `6e7ca053` は `target/BOOTX64.EFI.6e7ca053.bak` に退避。
>
> **2026-12-05 09:30 更新**: Boot 134（`e578916b`、全面エンコード版）でも
> メイン画面(surface=5/4/7)は `direct=0` のまま。他サーフェスは
> `direct=1/1049088` などでエンコードされている。`narrows=false` でも
> メインだけエンコードされないため、実際のパス終了時に
> `pass.color.store_op != Store` か、変換領域が空の可能性。`ExtendedPlanes` に
> `surface` を追加し、`extended_planes()` 終了時に
> `encode_surface/encode_stores/encode_conversions/encode_zero` を
> `GPU EXTENDED` に出すようにした。新しいローダ SHA-256
> `6e7ca05395e7d910ea6cd823af6d2f50a68f40f809b94bce99beadc11d8753ff`
> （84,925,440 B）、`setup.json` は `stela_version=6e7ca05395e7d910`。
> 旧 `e578916b` は `target/BOOTX64.EFI.e578916b.bak` に退避。
>
> **2026-12-05 08:20 更新**: Boot 133（`42200f0d`）の `GPU EXTENDED` で、
> メイン画面 surface=5 は `decoded=93〜101` と毎秒読み込まれるのに
> **`direct=0`（エンコード0回）**、別サーフェス8は `direct=1/1049088` と
> 全画面エンコードされていることが判明。storeする2プレーン面は
> `drawn` の絞り込みでエンコードが省略されていた。`extended_planes.rs` の
> `narrows: loads` を **`narrows: loads && !stores`** に変更し、storeする
> パスは常に全面をエンコードするようにした。新しいローダ SHA-256
> `e578916bbd9cf9a3f8e99ce129d642b98033774340f047b2e035e037ec4b1ab5`
> （84,924,928 B）、`setup.json` は `stela_version=e578916bbd9cf9a3`。
> 旧 `42200f0d` は `target/BOOTX64.EFI.42200f0d.bak` に退避。
>
> **2026-12-05 08:00 更新**: Boot 132（`e7c08e5d`、強制SHADER_WRITE除去版）は
> storageが113→60+53/118に半減し674秒まで生存したが、sampledが
> 75+44/76で満杯、メイン画面は依然 `kept_nonblack=0`、329秒以降はカーソルも
> 消えた。2プレーン変換の実行情報を得るため、`pass_times` にグローバル
> カウンタと直近storeパスの情報を追加し、`report_calls` で
> `GPU EXTENDED decoded/direct/copied/stamped surface= color= alpha= ...`
> を`--profile`なしで出すようにした。新しいローダ SHA-256
> `42200f0dfb84978b4404d5e95f16d3845c48569eeca8f39f896134b38998a2f1`
> （84,924,928 B）、`setup.json` は `stela_version=42200f0dfb84978b`。
> 旧 `e7c08e5d` は `target/BOOTX64.EFI.e7c08e5d.bak` に退避。
>
> **2026-12-05 07:20 更新**: Boot 130（`91e85d12`、直接エンコード版）は268秒に
> `storage=113+5/118` でdescriptor枯渇、270秒にゲストパニック。直接
> エンコードは未検証のまま。storage消費の大元は `effective_usage` が
> **書き込み可能な全フォーマットにSHADER_WRITEを強制**している行だったため、
> その行をコメントアウトした（レンダーターゲットごとのstorageビューを廃止）。
> メイン画面はカラーアタッチメント描画なので影響を受けにくいが、Core
> Animationのcomputeエフェクトは一部欠ける可能性。新しいローダ SHA-256
> `e7c08e5d6dcc2a624ae54f24a94d1c1263379ec4d474c26375114994a65ead87`
> （84,922,880 B）、`setup.json` は `stela_version=e7c08e5d6dcc2a62`。
> 旧 `91e85d12` は `target/BOOTX64.EFI.91e85d12.bak` に退避。
>
> **2026-12-05 02:30 更新**: 黒画面の原因は、メイン画面が `&b38`
> （RGB10A8_2P_XR10、2プレーン）で、そのプレーンが全ゼロのままDCPに渡ること。
> StelaのCPUコンポーザはplain前提で読むが、GPU側のエンコードが届いていない。
> `render.rs` の2プレーンエンコードで、大きい領域は**デバイスコピーに書いて
> から行へコピー**するstaged経路を通るため、その書き戻しを疑い、
> `stages = false` にして**直接プレーンへ書く**実験版を作成。新しいローダ
> SHA-256 `91e85d122bf55d078071f032ceb81571b0e621a9a5f7731b6a666ef3e49a2a5b`
> （84,922,880 B）、`setup.json` は `stela_version=91e85d122bf55d07`。
> 旧 `16363add` は `target/BOOTX64.EFI.16363add.bak` に退避。
>
> **2026-12-05 01:45 更新**: Boot 127（`30ff93ae`）のレイヤー診断で
> **メイン層は存在**していた。`count=2`：
> `Layer { surface: 1366x768, stride:5504, format:Xr10A8{alpha:4374528},
> iova:81920, id:5 }` と `128x128 Bgra8888` のカーソル層。
> CPUコンポーザはメイン層を黒くしていた。Xr10A8は2プレーンで、アルファ
> プレーンが0だと straight-over-black で色が0になる。そこで最下層の
> 全画面レイヤーは**アルファプレーンを読まず不透明として色プレーンを表示**
> するよう変更（`scanout.rs` の `alpha` と `compose` のdirect_base分岐）。
> 新しいローダ SHA-256
> `16363add2b37cb5173ee1de55253f333fe83c2c9ee5afcc7413d5af2536db02e`
> （84,925,440 B）、`setup.json` は `stela_version=16363add2b37cb51`。
> 旧 `30ff93ae` は `target/BOOTX64.EFI.30ff93ae.bak` に退避。
>
> **2026-12-05 01:30 更新**: Boot 126（`dea66505`）で保持フレーム診断が確定。
> `kept_sampled=264 kept_nonblack=0`、つまり**Stelaが保持しパネルへ書く合成
> フレームは完全な黒**。変化行の `nonblack=26/11008` だけが `(16,2)` で色が
> 回る**ビーチボール**だった。表示コピーは忠実で、ゲストの合成結果が
> 「黒＋カーソル」。次に `GopScanout::try_present_gpu` へ診断を追加し、DCPから
> 渡るレイヤー一覧 `SCANOUT layers n= count= [...]` を出すようにした。
> カーソルだけならDCP合成モデルの欠落、メインサーフェスがあればGPU描画側。
> 新しいローダ SHA-256
> `30ff93ae31991d7bd0a4d9b49f04172d87a358bd30ca5fdea7ca0e63d85515bc`
> （84,925,440 B）、`setup.json` は `stela_version=30ff93ae31991d7b`。
> 旧 `dea66505` は `target/BOOTX64.EFI.dea66505.bak` に退避。
>
> **2026-12-05 01:05 更新**: Boot 125（`8a298941`）で `SCANOUT present` が
> 出た。最初のフレームは `nonblack=0`、以降もダメージ行の非黒は
> `26/11008` 程度で、`(16,2)` 付近の色が黄→青緑→赤→緑と変わる
> **虹色の回転カーソル**だけだった。ただし `try_present_rows` はダメージ行
> しか渡さないため、保持フレーム全体を64行/64pxおきにサンプリングする
> `kept_nonblack` を追加。多い場合はパネル書き込み経路、ほぼ0ならゲストの
> コンポジットが黒（GPU描画側）と判定する。新しいローダ SHA-256
> `dea66505f9ec4705927e766985d97f7c471f665849a0b672dba2229fa20b0362`
> （84,922,368 B）、`setup.json` は `stela_version=dea66505f9ec4705`。
> 旧 `8a298941` は `target/BOOTX64.EFI.8a298941.bak` に退避。
>
> **2026-12-05 00:40 更新**: Boot 124（`3d80a4e3`）は診断が `present` にあり
> `try_present_rows` を通るDCP経路では出なかった。暖かいキャッシュで294秒に
> Chooser起動、`presented_60s=1501` まで描画したが420秒に
> `storage=113+5/118` でOOM、424秒に停止。診断を `try_present_rows` に移し、
> DCPから渡る行をサンプリングして `SCANOUT present n= sampled= nonblack=
> first=...` を先頭3回と10秒ごとに出すようにした。新しいローダ SHA-256
> `8a298941ec59465d89ae287abb731e1e73fcf0aad1a9ff3d40d5075433dab316`
> （84,920,832 B）、`setup.json` は `stela_version=8a298941ec59465d`。
> 旧 `3d80a4e3` は `target/BOOTX64.EFI.3d80a4e3.bak` に退避。
>
> **2026-12-05 00:25 更新**: Boot 123（`edf67dea`、`[76,118,32,6,6]`）は
> 972秒にChooser起動、`presented_60s=2010`（約33fps）まで描画したが、
> 1210秒に `storage=112+4/118 asked=10` でOOM、1214秒に停止。画面は
> **カーソルだけ**。UIは提示されているのに表示されないため、
> `GopScanout::present` に診断を追加し、先頭3回と10秒ごとに
> `SCANOUT present n= sampled= nonblack= first=...` を出すようにした。
> 非黒ピクセルが多ければゲストは描画済みでコピー経路が黒、ほぼ0なら
> ゲストのコンポジットが黒。新しいローダ SHA-256
> `3d80a4e35c3abf313809e0a0ef2b6382675f501c84ec6f6dd16a87fd38ee9a24`
> （84,919,808 B）、`setup.json` は `stela_version=3d80a4e35c3abf31`。
> 旧 `edf67dea` は `target/BOOTX64.EFI.edf67dea.bak` に退避。
>
> **2026-12-04 23:45 更新**: Boot 122（`1115a8de`、シングルサンプルstorage停止版）は
> 312秒に `storage=93+5/102 asked=10` でOOM。`attachment_storage` ではなく
> `effective_usage` が**書き込み可能な全形式にSHADER_WRITEを強制**しており
> （Core Animationが宣言なしでrender targetをcomputeで書くため）、
> そのstorageビューが93枠を消費していた。ただし同時使用は
> `sampled=52 storage=93 samplers=8` の153枠で、238に余裕があるのに
> 配分が偏っていた。samplers 56は実使用8〜26で約30枠が無駄だったため、
> `[68,102,56,6,6]` → **`[76,118,32,6,6]`** に再配分。storage実質117、
> sampled実質75、samplers実質31。新しいローダ SHA-256
> `edf67dea493869565987033e3b427119007b6e016a988a3c3bec24b13163e85c`
> （84,918,784 B）、`setup.json` は `stela_version=edf67dea49386956`。
> 旧 `1115a8de` は `target/BOOTX64.EFI.1115a8de.bak` に退避。
>
> **2026-12-04 23:20 更新**: Boot 120/121（`6cfa8166`、アイドルretire版）は
> `sampled=67+58/68` / `storage=92+4/102` のように**解放待ち**が積もって停止。
> 生きた使用はわずかで、容量ではなくWindowServerのフレーム保持が原因と判明。
> さらに、前回の `queue.rs` のnull束縛はオンデマンドの3枠だけで、本当の生成元は
> `resource.rs::attachment_storage` が**すべてのシングルサンプル・レンダーターゲット**
> に `STORAGE` を付け、`shader_views` がレベル毎にstorageビューとdescriptorを
> 作っていたこと。`&& descriptor.texture_type.is_multisample()` を追加し、
> MSAAのレンダーターゲットだけがstorageビューを持つようにした。シングル
> サンプルのframebuffer readはnull descriptorを読む。storage使用は92→数個に
> 減る見込み。新しいローダ SHA-256
> `1115a8deff369f9330b7543f2493efd09672a858fb4a143a7622ea1db8d8b1fd`
> （84,918,784 B）、`setup.json` は `stela_version=1115a8deff369f93`。
> 旧 `6cfa8166` は `target/BOOTX64.EFI.6cfa8166.bak` に退避。
>
> **2026-12-04 20:40 更新**: Boot 119（`4add17f7`、再利用キャッシュ解放版）は
> `recycled=5/24M` まで減り、GUIも継続したが、856.1秒に
> `storage=98+26/102 asked=10` でOOM。`in_flight=0` なのに `retiring=26` が
> 戻らなかった。`queue.rs::poll_inner` がアイドル時に早期リターンし、
> `destruction_left` のときしか `retire()` を呼んでいなかったのが原因。
> アイドル時も必ず `retire(self.completed)` するよう変更。これで確保失敗時の
> `poll()` が解放済み26枠を回収し、生きた72+10=82で収まる見込み。新しいローダ
> SHA-256 `6cfa8166d9ba4fd6df9a8ed05fe214a025d9f5d36c5a24a5eca5add9e4f3e350`
> （84,918,784 B）、`setup.json` は `stela_version=6cfa8166d9ba4fd6`。
> 旧 `4add17f7` は `target/BOOTX64.EFI.4add17f7.bak` に退避。
>
> **2026-12-04 20:15 更新**: Boot 118（`fd9e1d1f`、`[68,102,56,6,6]`）は
> 984.8秒にLanguage Chooser起動、`presented_60s=187` まで描画したが、
> 1274.4秒に `storage=101+0/102 asked=10` でOOM。容量を増やしても使用量が
> 上限まで伸びた（88→101）。原因は**破棄済みテクスチャの再利用キャッシュ**で、
> `RECYCLED_TEXTURES=128` / `RECYCLED_BYTES=256MB` の間はdescriptorを保持する。
> 1275秒で `recycled=33/59M`。そこで `view_descriptors` の確保失敗時に
> `poll()` → `trim_recycled(0,0)` → `poll()` → 再試行、つまり再利用キャッシュを
> 空にしてdescriptorを回収するようにした。新しいローダ SHA-256
> `4add17f76e44863df1ebb6152c2dfeac5896315bcb282df1f5d5d60e16c77aab`
> （84,918,784 B）、`setup.json` は `stela_version=4add17f76e44863d`。
> 旧 `fd9e1d1f` は `target/BOOTX64.EFI.fd9e1d1f.bak` に退避。
>
> **2026-12-04 19:40 更新**: Boot 117（`71f95dfd`、アタッチメントstorage停止版）は
> 289.5秒にLanguage Chooser起動、`presented_60s=394` まで描画したが、
> 293.4秒に `storage=88+0/92 asked=10` でOOM。アタッチメント停止で減ったのは
> 91→88の3枠だけで、88枠はアプリ自身のSHADER_WRITE用storageテクスチャだった。
> 必要は98枠。binding table 240内でsamplersを56まで削り、配分を
> `[70,92,64,6,6]` → **`[68,102,56,6,6]`** に変更（storage実質101、必要98に
> 3枠余裕）。新しいローダ SHA-256
> `fd9e1d1f2ca2f26f3f53af275163be3f1612212b6de0b9ec3dfdf640b84144ff`
> （84,918,272 B）、`setup.json` は `stela_version=fd9e1d1f2ca2f26f`。
> 旧 `71f95dfd` は `target/BOOTX64.EFI.71f95dfd.bak` に退避。
>
> **2026-12-04 19:20 更新**: Boot 116（`02d12593`、poll再試行版）は292秒に
> Language Chooser 起動後、**296秒で `storage=91+0/92` asked=1** でOOM。
> retiring=0 のためpollでは回収できず、91枠すべてが実使用だった。原因は
> `device/queue.rs` が**すべてのカラーアタッチメントにframebuffer読取用の
> storageビューを無条件で作っていた**こと。binding table 240の制約で
> storageをこれ以上増やせないため、通常のレンダーターゲットは
> `ResourceId::NULL` を束縛し、storageビューを作らないように変更。
> `[[color(n)]]` を読むシェーダはゼロを読む（ガラスSDF部分は色が崩れる可能性）。
> averaged attachment と fragment test のコピーは従来どおり。新しいローダ
> SHA-256 `71f95dfd73b7d7465e1cf5dcdc2a22d63e6a979271ada320a2104999fab4c386`
> （84,918,272 B）、`setup.json` は `stela_version=71f95dfd73b7d746`。
> 旧 `02d12593` は `target/BOOTX64.EFI.02d12593.bak` に退避。
>
> **2026-12-04 18:55 更新**: Boot 115（`73e77aa4`、暖かいキャッシュ）は
> `path_blit` を210秒で復元、289.9秒にLanguage Chooser起動、
> `presented_60s` が 1106→1352→1406→1373 と約1400フレーム/分で描画。
> しかし644秒に `storage=91+10/92` で1枠足りずOOM。同時刻に
> `GPU SLOW commit record_us=1789661` と `DCP fence_timeouts=1` が出ており、
> **GPU完了待ちの解放済みディスクリプタ10枠が、長いcommitの間だけ戻らない**
> 状態だった。そこで `device/resources.rs::view_descriptors` を変更し、
> sampled/storageの確保失敗時に `self.poll()` で完了と保留コマンドを進めて
> から再試行するようにした。新しいローダ SHA-256
> `02d1259333a8228d1da9d00975d03cb0c05abce8c5caece32a5a3ac9f802d5bc`
> （84,918,784 B）、`setup.json` は `stela_version=02d1259333a8228d`。
> 旧 `73e77aa4` は `target/BOOTX64.EFI.73e77aa4.bak` に退避。
> 画面が「カーソルだけ」なのは、1400フレーム提示と表示が一致しておらず、
> メイン画面のスキャンアウト経路も別途疑う必要がある。
>
> **2026-12-04 16:10 更新**: Boot 112/113 で **VA拡張は成功**。しかし次は
> **storage image descriptor の枯渇**に当たった。Boot 113（暖かいキャッシュで
> `path_blit` 211秒復元、GUI 234秒）は300.7秒に
> `storage image descriptors asked=10 in_use=37 count=42` で
> 10レベルの `Rgba16Float 776x24` が確保できず、再試行ループの後310.8秒に
> ゲストパニック。ディスクリプタ配分を
> `[56,42,128,6,6]` → `[70,92,64,6,6]` に変更（合計238のまま）。
> storage 42→92、sampled 56→70、samplers 128→64（実測最大26）。
> 新しいローダ SHA-256
> `73e77aa4902bd5f9253bb66a8e17bce618694e8539852cdcf845ebddf3a39601`
> （84,918,272 B）、`setup.json` は `stela_version=73e77aa4902bd5f9`。
> 旧 `8d068932` は `target/BOOTX64.EFI.8d068932.bak` に退避。
> 配分変更でキャッシュのレイアウトキーが変わるため、次の起動は一度だけ
> `path_blit` を再コンパイルする。
>
> **2026-12-04 15:30 更新**: 暖かいキャッシュ（`0afb8ee1`）で **GUIが約3分**に
> 短縮（前回990秒）。Language Chooser まで進み presented も動いたが、
> 画面は黒＋矢印カーソルで停止。原因は hasvk の **ANV仮想アドレス低ヒープが
> 384MB** しかないこと。`anv_allocator.c:1584 failed to allocate virtual
> address for BO` が Language Chooser の33/66MBインポートと100MBの
> 3840x2159 Rgba16Unorm 12レベルテクスチャで発生していた（物理は
> driver heaps use=365/1330M で余裕あり）。`anv_private.h` の
> `LOW_HEAP_MAX_ADDRESS` を 768MiB → **2GiB-1** に拡張（Gen7.5の
> 31-bit PPGTTの上限まで）。Mesa commit `7d509565`、patch `0069`。
> 新しいローダ SHA-256
> `8d068932c55ffb3b6de19a583bad9aa8bbabd61e5dba34267fac256f438729be`
> （84,918,272 B）、`setup.json` は `stela_version=8d068932c55ffb3b`。
> 旧 `0afb8ee1` は `target/BOOTX64.EFI.0afb8ee1.bak` に退避。
> `pipeline.bin` の暖かいキャッシュはそのまま。
>
> **2026-12-04 12:30 更新**: Boot 109（`a9b9c4b8`、`SLICE_MICROS=10ms`）は
> 850秒で停止。`path_blit` は未完了のまま、ELKのレジスタ割当
> （`ra_add_node_interference → ralloc_array_size → malloc`）が **NULLを
> 返されて** `cr2=0x14` で落ちた。850秒時点で `heap=3602M/3780M`、
> `libc`（Mesa/ELK）は2465M。10ms化で1回の再開の仕事量は増えた
> （`ran_us` 最大20.8秒）が、**接続が切れるたびに約250MのELK/ralloc
> アリーナが解放されず残る**ため、12回の再試行で尽きた。
> そこで `service/shared.rs::disconnect` を変更し、**未着手のキュー済み
> ジョブだけ捨て、実行中のジョブは完走させる**ようにした。再試行は同じ
> コンパイルに合流し、アリーナは1個で済む。新しいローダ SHA-256
> `0afb8ee140dad9a59ebcb10999a077c370a0752b77a97fb4729ddf10145387d8`
> （84,918,784 B）、`setup.json` は `stela_version=0afb8ee140dad9a5`。
> 旧 `a9b9c4b8` は `target/BOOTX64.EFI.a9b9c4b8.bak` に退避。
>
> **2026-12-04 11:35 更新**: `SLICE_MICROS` を **2ms → 10ms** に変更して
> ビルド・USB書き込み済み。`SLICE_MICROS` は呼び出し待ちのコンパイルが
> 1回の再開で行う仕事量を決める。`path_blit` の初回コンパイル（CPU約149秒）
> が実効数倍速くなり、WindowServer の50秒リトライがヒープを食い潰す前に
> 完了する狙い。新しいローダ SHA-256
> `a9b9c4b87bef49822c4630efaf4a56ff8997eda73ebed83c63d4815f68257977`
> （84,918,784 B）、`setup.json` は `stela_version=a9b9c4b87bef4982`。
> 旧 `f80765c2` は `target/BOOTX64.EFI.f80765c2.bak` に退避。
> `pipeline.bin` には完了済みパイプラインが保存済み（`path_blit` は未収録）。
>
> **2026-12-04 11:20 更新**: Boot 108（`f80765c2`、`[56,42,128,6,6]`、
> blank `pipeline.bin` あり）は **803.9秒でホストのヒープ枯渇**により停止
> （`STELA FATAL ... no room for 9584 bytes ... heap=3718M/3782M
> carved=3768M largest=0M`、続いて vector=14 と `STELA STOPPED code=0x11`）。
> GPU の OOM ではない。`path_blit` はまだコンパイル中で、WindowServer が
> 50秒ごとに11回再起動する間に Mesa/LLVM の C ヒープ（`libc`）が
> 1回あたり約250M 増えた（766秒で `libc=2495M`、Boot 107 は同日刻で
> `libc=1899M`）。Boot 107 は 674秒以降 WindowServer の再起動が軽い接続
> （`made=15`）に変わってヒープが 2.9G で止まり、879秒に `path_blit` が
> 完了して難を逃れた。つまり「初回コンパイル約11分」と
> 「再起動ごとの約250Mリーク」の競争で、今回は3回ほど多く再起動して負けた。
> blank にした `pipeline.bin` には完了した分だけが保存され（先頭は
> `STLJRNL1` のジャーナル）、`path_blit` はまだ入っていない。
>
> **2026-12-04 11:00 更新**: Boot 107（`f80765c2`、`[56,42,128,6,6]`、
> `pipeline.bin` 削除）で **GUI到達**。`path_blit_vert_lph` +
> `attachment_clear_frag_lph` の新規コンパイルが **879秒**に完了し、
> **1043.7秒**に `Language Chooser: opened the accelerator`。
> つまり配分変更は正しく、以前の「コンパイルがハング」は誤りで、
> **初回コンパイルが約11分かかるだけ**だった。`pipeline.bin` が無いと
> 毎回コンパイルし直すため、blank 64MB を作り直して保存できるようにした
> （`dd if=/dev/zero of=pipeline.bin bs=1M count=64`）。
> WindowServerは879秒まで約50秒ごとに再起動を繰り返すが、
> コンパイル完了後は `made=101 objects=63 allocated=36M` まで進む。
> 次回は「初回コンパイル→保存→2回目で高速化」を確認する。
>
> **2026-12-04 10:05 更新**: Boot 105（`f9e9ac24`、`[48,48,128,7,7]`）は
> GUIに到達せず、WindowServerが早期終了を繰り返した
> （`made=33 objects=26 allocated=6M calls≈73`、`last_op=0x301`、swap 0回）。
> Boot 104（GUI到達）との差は **sampled image 56→48**。WindowServerは
> 64スロット配列を使うため48では起動しない。そこで
> **`[56, 42, 128, 6, 6]`** に再配分（sampled 56、storage 42、texels 6）。
> 29+10=39 のstorage需要は42で収まる。
>
> 書き込み済みローダ: SHA-256
> `f80765c2de05de0b764e6ca4c9d1fc3864a552998f4b3fafdeff22aba2c4e030`
> （84,918,784 B）、`setup.json` は `stela_version=f80765c2de05de0b`。
> 旧ローダは `target/BOOTX64.EFI.f9e9ac24.bak` に退避。
>
> **2026-12-04 09:05 更新**: storage image descriptorを48枠へ増やした版を
> **USBへ書き込み済み**。SHA-256
> `f9e9ac243e20eaf34370670708ddf3ccbcdddad3d4f2adffbb1d49c6d3614e61`
> （84,918,784 B）、`setup.json` は `stela_version=f9e9ac243e20eaf3`。
> 旧ローダは `target/BOOTX64.EFI.9223a1d8.bak` に退避。
>
> **2026-12-04 09:00 更新**: Boot 104（`9223a1d8`）で **GUI到達**:
> マウスポインタ描画、`Language Chooser`、`MenuBarAgent`、
> `presented_60s=11`、入力も `last_input_s=50` で反応。
> その後の黒画面は表示経路ではなく、299.5秒の
> **storage image descriptor枯渇**（`storage=29+0/32`、
> `Rgba16Float 776x24 levels=10` がレベル毎に1枠必要）による
> NewTexture OOM → WindowServerクラッシュ → `--stop-on-crash`。
> 対策として hasvk のヒープ配列を `[56,32,128,11,11]` →
> **`[48,48,128,7,7]`**（合計238は維持）に再配分した。
>
> **ビルド済み・USB未書き込み**:
> SHA-256 `f9e9ac243e20eaf34370670708ddf3ccbcdddad3d4f2adffbb1d49c6d3614e61`
> （84,918,784 B）。USBにはまだ `9223a1d8` が入っている。
> 書き込み指示があれば `target/boot/.../stela-dist.efi` をESPへ。
>
> **2026-12-04 08:40 更新**: Boot 103（`8bccce5e`、退役ファームウェア
> フレームバッファへ提示）は `DISPLAY no GPU output has a display: ...
> copied to the firmware's framebuffer` を選択。ただし画面は
> 「Starting the GPU」で止まったまま。原因は、退役した画面のコンソールを
> 再取得していなかったこと（`awaited` 経路だけが
> `console::reclaim_after_retirement()` を呼んでいた）。`firmware_scanout`
> の退役分岐でも `reclaim_after_retirement()` を呼び、ステータス行の描画を
> 再開するようにした。最初のゲストフレームで `take_screen()` が
> コンソールを解放し、ファームウェアバッファにGUIが出る想定。
>
> 新しいローダ: SHA-256
> `9223a1d8ba09c98894233748323b55cdf2bc8c85dc4ade89e24a8138c305cbb1`
> （84,918,784 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=9223a1d8ba09c988`。旧ローダは
> `target/BOOTX64.EFI.8bccce5e.bak` に退避。
>
> **2026-12-04 08:00 更新**: Boot 102（i915 display有効 `d6752055`）は
> パネル検出（eDP-1 1366x768、backlight 872/872）まで成功したが、
> 画面は黒（バックライトなし）でログも114秒で途切れた。
> そこで安定構成（`i915.disable_display=1`）に戻し、**退役した
> ファームウェアフレームバッファへゲストのフレームを提示**するようにした。
> `firmware_scanout` は `available()` で退役画面を除外していたが、
> `unfenced()` して `GopScanout` を使う。`console::reclaim_after_retirement`
> がテキストを描いている画面なので、最初のゲストフレームで
> `take_screen()` がコンソールを解放し、GUIが表示される想定。
>
> 新しいローダ: SHA-256
> `8bccce5ee7015bae04698a210eaec60015e6a4c673686f18ecd78cf309c162f1`
> （84,918,272 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=8bccce5ee7015bae`。旧ローダは
> `target/BOOTX64.EFI.d6752055.bak` に退避。
>
> **2026-12-04 07:25 更新**: Boot 101でついに **swap/present成功**
> （401秒・490秒、`presented_60s=1,1,3`、`D594 swap_complete`）。
> WindowServerは540秒以降安定し、2396秒（40分）無停止。
> ただし画面には**Stelaのテキストが延々と出る**状態。原因は
> `KmsScanout.display = None`（`no GPU display shows the guest's frames` /
> `IOMFB composes on the CPU`）で、macOSのフレームが「どこにも表示されない」こと。
> パネルにはテキストコンソールだけが出ていた。
> 対策として `i915.disable_display=1` を外し、**i915のdisplay側を有効化**。
> PPSの既存回避策（linux `0235`、PP_ONでPP_READY無し）で
> macOSが残したパネル状態でもprobeできる想定。
>
> 新しいローダ: SHA-256
> `d6752055f1926f6c38afe6a2649aafe9dfb2a35c6a2310e9668bcbb5587afe20`
> （84,918,784 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=d6752055f1926f6c`。旧ローダは
> `target/BOOTX64.EFI.3f5e5fa8.bak` に退避。
>
> **2026-12-04 05:40 更新**: 「3. WindowServer再起動の理由」から再開。
> 接続が閉じたとき、その接続の
> `process`（`WindowServer[pid]`）、作成オブジェクト数、保持オブジェクト数、
> 保持バイト数、呼び出し回数、**最後の操作**をログに出すようにした
> （`GPU CONNECTION CLOSED id=... process=... calls=... last_op=0x...`）。
> vblank常時化は撤回済み（`vsyncs()` は `notified && active`）。
>
> 新しいローダ: SHA-256
> `3f5e5fa803251e1c0eb8e0c5472ee9b02a5a8ef4f0f5a2f9c058cce1105cb631`
> （84,918,784 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=3f5e5fa803251e1c`。旧ローダは
> `target/BOOTX64.EFI.65c07da0.bak2` に退避。
>
> **2026-12-04 05:15 更新**: Boot 100（vblank常時化 `d4fc807b`）は
> **64.15秒で macOS カーネルの data abort** により停止した
> （`Kernel data abort. at pc 0xfffffe003ab61334`、`--stop-on-crash` で停止）。
> 表示点灯前/APの通知クライアント未登録の段階で `D588` vblankコールバックを
> 送ったためと判断。`vsyncs()` を `notified && active` に戻し、
> USBは安定版 `65c07da0`（Boot 99: 70分安定・store全ヒット・GUIなし）へ
> **ロールバック済み**。`setup.json` も `65c07da09039fa23` に戻した。
> 次は「表示がゲストに開かれた後だけvblankグリッドを走らせる」など、
> より安全な条件で試す。
>
> **2026-12-04 04:45 更新**: Boot 99は**約70分（4231秒）停止せず**、
> GPU FAULT/ENOMEMなし。pipeline storeは全ヒット（`misses=0`）、
> `GPU JOB DROPPED` も動作。ただし `presented_60s=0` のまま。
> WindowServerは約60〜80秒ごとに再起動を繰り返し、
> `swap_start_dcp/swap_submit_dcp` が一度も来ない。
> DCPの表示クライアントは171秒に開き、269.8秒に閉じた後
> 再オープンされない。`update_notify_clients_dcp` が全ゼロで、
> モデルがvblankを「リスナーがいるときだけ」生成していたため、
> WindowServerが最初のvsyncを待って描画を始められない可能性がある。
> そこで `vsyncs()` を **表示が点灯していれば常に真**に変更し、
> vblankグリッドをハードウェア同様に走らせるようにした。
>
> 新しいローダ: SHA-256
> `d4fc807b6dd9fe6e8b6ac07ce8b88408e2e30467b078d0abab2f80a60c3cec45`
> （84,916,224 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=d4fc807b6dd9fe6e`。旧ローダは
> `target/BOOTX64.EFI.65c07da0.bak` に退避。
>
> **2026-12-04 00:55 更新**: Boot 98は15分超（952秒）生存し、i915の
> ENOMEM/デバイスロストは解消。pipeline storeも `stored=4301028
> generation=14 blobs=19` で読み込み継続。残る問題は **コンパイルの待ち**:
> `GPU STORE ... misses=1 miss_longest_us=452722548`（452秒）と
> `GPU JOBS longest_queued_us=453263133`。WindowServerは281秒で一度
> ディスプレイを閉じ、353秒に再接続したが、古い接続が残したコンパイル
> ジョブがキューを塞いでいた。`disconnect` でその接続のparked callと
> queuedジョブを破棄し、実行中のジョブも破棄するようにした
> （`GPU JOB DROPPED ... compiles=...`）。あわせて、Boot 98で保存した
> generation 15〜20（未キャッシュだったレンダーパイプラインを含む）が
> storeに残っているため、次回はヒットが増える見込み。
>
> 新しいローダ: SHA-256
> `65c07da09039fa2364b6e8108f2d61317444c66301ffe7b3cfe8b5dfb31e07af`
> （84,916,736 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=65c07da09039fa23`。旧ローダは
> `target/BOOTX64.EFI.c6de0dfa.bak` に退避。
>
> **2026-12-03 23:45 更新**: Boot 97は descriptor OOM が消え（storage=32の
> 再配分が有効）、pipeline store も `stored=3091724 generation=9` で読み込み
> 継続。残る停止は650秒の **i915 ENOMEM → VK_ERROR_DEVICE_LOST**:
> `nonblocking allocation with no ready slot from cache active_node`。
> `i915_active` のノードをツリーのspinlockに入る前に `GFP_KERNEL` で確保し、
> slabを成長可能にした（ブロック不可時は従来のGFP_ATOMICにフォールバック）。
> Linux `3919dbdd0` / パッチ `0238-take-an-active.patch`。
>
> 新しいローダ: SHA-256
> `c6de0dfadc433379204741f1c5c9edaff19c624521a3aca30c8c3784648fbb54`
> （84,914,688 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=c6de0dfadc433379`。旧ローダは
> `target/BOOTX64.EFI.41bbafdc.bak` に退避。
>
> **2026-12-03 22:55 更新**: Boot 96で pipeline store の**読み込み**に成功
> （`stored=3091724 generation=9 blobs=14`）。一方、WindowServerは239秒で
> 同じ `operation 515`（NewTexture, format 115 = Rgba16Float）のOOM。
> 追加した確保側の診断は出ず、`reclaiming` を通らない段階で失敗していた。
> 原因は hasvk（descriptor indexing非対応）のヒープ配列で **storage image が
> 16枠しかなく、OOM時に 15/16** だったこと。配列を
> `[64,16,128,15,15]` → `[56,32,128,11,11]`（合計238は維持）に再配分し、
> `new_texture` の失敗段階（descriptor/views/adoption）と
> sampled/storage descriptorの使用数をログに追加。オブジェクト表のOOMも
> 識別できる文言にした。
>
> 新しいローダ: SHA-256
> `41bbafdce31ec75a122f200e9f99d33007a1316259d178874e1125f525de3e70`
> （84,914,688 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=41bbafdce31ec75a`。旧ローダは
> `target/BOOTX64.EFI.855f2e72.bak` に退避。
>
> **2026-12-03 22:25 更新**: Boot 95で `STORE partition set writable=false` →
> `STORE pipeline.bin partition=true` を確認し、`PIPELINES saved` が
> generation 1〜9まで進んだ（`pipeline.bin` の先頭が `STLJRNL1`＋`PIPELINE`
> に変化。mtimeが古いのはextents直接書き込みの仕様）。bindless `a0` の
> GPU FAULT も消え、`fixed_frag` は完走（`GPU TIMES ... fixed_frag_lph_cpf`）。
> 残る停止は 660秒の **WindowServerのテクスチャOOM**（format 115 =
> Rgba16Float）。`GPU REFUSED out of memory` に要求サイズと拒否理由
> （`over_cap`/`share_refuses`、shareのheld/limit/base、driver heaps）を
> 出す診断を追加した。
>
> 新しいローダ: SHA-256
> `855f2e72c9f0a5a06fdbec4fcf5ecad7f54eaafe3552308207755ce9785a417e`
> （84,912,128 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=855f2e72c9f0a5a0`。旧ローダは
> `target/BOOTX64.EFI.1ddd4a8f.bak` に退避。
>
> **2026-12-03 21:30 更新**: Boot 94で `budget=0 allocated=false` を確認。
> 翻訳パックが書けないため `install` が `None` を返し、pipeline store まで
> 開かれていなかった。`Installed { partition, writable }` に分離し、
> 書き込み不可でも **storeのパーティションを保持**、`pipelines::prepare()`
> を常に呼ぶようにした（`STORE partition set writable=...`）。
> 併せて gfx7 の bindless sampler を無効化: `anv_descriptor_requires_bindless`
> が `has_bindless_samplers=false` なら false を返し、`a0` ではなく
> binding table 経由の直接sendになる（Mesa `e2a1b2f5`、パッチ
> `0068-do-not-require.patch`）。
>
> 新しいローダ: SHA-256
> `1ddd4a8ffcbcff9a63c14cc16af9d7f67ee58c67c3c832aa7c2b4b77f6be46f9`
> （84,908,544 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=1ddd4a8ffcbcff9a`（0xFFで壊れていたため11/30の控えから復元）。
> 旧ローダは `target/BOOTX64.EFI.99e248ec.bak` に退避。
>
> **2026-12-03 20:25 更新**: Boot 93は15分超まで生存し、WDT/GPU FAULT
> なし。`HASVK LAYOUT ... array=16 bindless=0` を確認。`fixed_frag` は
> bindless `a0` sendを使うが、Gen7.5は `has_bindless_samplers=false`。
> 対策として `fixed_frag_lph_cpf` を **SIMD8のみ**でコンパイルする
> ようにした（`elk_fs.cpp`、Mesa `7d3a24cc`、パッチ
> `0067-keep-the-generic.patch`）。シェーダダンプは無効化。
> store/WDT診断（`STORE partition=...`、`TRANSLATIONS install ...`、
> `GUEST PANIC ... --stop-on-crash`）は前回のまま。
>
> 新しいローダ: SHA-256
> `99e248ecb0d92c0b8bbbffa6aeed483a9ae75ee3ddecdcb584f6f10646ec0224`
> （84,906,496 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=99e248ecb0d92c0b`。旧ローダは
> `target/BOOTX64.EFI.0e396e17.bak` に退避。
>
> **2026-12-03 13:10 更新**: Boot 91で描画パイプライン
> (`fixed_*` / `path_blit_*`) のGPUデバイスロストを確認。storeは
> `PIPELINES not written` のまま。原因は `translations::install` が
> `*boot = Some(Boot { partition: None })` でBootごと差し替え、
> storeのパーティションを捨てていたこと。既存 `partition` を引き継ぐ
> よう修正した。加えて `fixed_frag_lph_cpf` のELK逆アセンブリを
> ログに出す診断を追加（Mesa `8df83be6`、パッチ
> `0065-dump-the-generic.patch`）。
>
> 新しいローダ: SHA-256
> `e1314598a9ee73fc805bf469ad0006c09b39412e91a0b29acf3ab14f54b36818`
> （84,904,960 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=e1314598a9ee73fc`。旧ローダは
> `target/BOOTX64.EFI.41910d77.bak` に退避。
>
> **2026-12-03 12:40 更新**: 2点実装。
> - `with_store_file` が `boot.partition` を `take()` していたのを、
>   借用の `BytesRef` に変更。`Fat32::open` が失敗してもパーティションを
>   失わないので、停止時の `PIPELINES not written: the store's partition is
>   not open` が解消される見込み。
> - compute pipeline作成後にドライバのexecutable codeが空なら破棄して
>   `Error::Invalid("empty compute shader")` を返すチェックを追加。
>   ただし hasvk は `reads_representations` が false（NVKのみ）なので、
>   fault dumpの `code=0` は内部表現を出さないための表示上のもので、
>   このチェックはHaswellでは実質無効。実際の `ci_clampRect...` の
>   デバイスロストは別のhasvkハングとして残る。
>
> 新しいローダ: SHA-256
> `41910d77eaf6a3b6b8e9f8e658f27cf5e78e4ec94719113db59d5673db2e7dea`
> （84,904,448 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=41910d77eaf6a3b6`。旧ローダは
> `target/BOOTX64.EFI.8ef51907.bak` に退避。
>
> **2026-12-03 12:00 更新**: Boot 89で `--stop-on-crash` の絞り込みは
> 効いた（airportd/Bluetoothでは止まらない）が、GPU FAULTの前に
> 620.643秒で `HASVK ALU unimplemented op=374`。
> NIR命令は `%186 = u2u32 %5` で、ELKのvec4バックエンドが
> `u2u32` を実装しておらず `UNREACHABLE` → `int3`
> (`image+0x1d7614a`) で停止していた。
>
> `elk_vec4_nir.cpp` の `nir_emit_alu` に FS と同じ
> `case nir_op_i2i32: case nir_op_u2u32:`（MOV）を追加。
> Mesaコミット `e8c51cf9`、パッチ `0064-handle-a-32.patch`。
>
> 新しいローダ: SHA-256
> `8ef519071ed0ee1365d9c2422e4a09abc356ae572fd1e9b3f55aa7d19fdddbdf`
> （84,896,768 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=8ef519071ed0ee13`。旧ローダは
> `target/BOOTX64.EFI.6f4cf4ef.bak` に退避。
>
> **2026-12-03 11:28 更新**: Boot 88で `--stop-on-crash` が効き、
> 987秒→**257秒**で停止（`STOP first crash` / `STOP reset: Halt` /
> `STELA STOPPED code=0x15`）。ただし止まったのは
> `airportd`/Bluetooth系の無関係なクラッシュで、GPU FAULTには
> 到達していなかった。また `PIPELINES not written: the store's
> partition is not open` でstoreは未保存。
>
> 2点修正:
> - `--stop-on-crash` は **WindowServer / iconservices / StelaGPU**
>   などGPUクライアントのクラッシュだけ停止（airportd/Bluetoothは無視）
> - `pipelines::write()` を `machine.discard_every_block()` の**前**へ移動
>   （discardがstoreのパーティションを閉じるため）
>
> 新しいローダ: SHA-256
> `6f4cf4ef028df0b367ee6f7dc43a702b93844a1e507f670b7ad936bc414fbd0d`
> （84,896,768 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=6f4cf4ef028df0b3`。旧ローダは
> `target/BOOTX64.EFI.f99a02ce.bak` に退避。
>
> **2026-12-03 10:50 更新**: Boot 86でNIRプリエンプションも効き、
> `0x103` が26,000スライス以上で進行（`_ci_sampler_builder` →
> `_ci_grab` → `fixed_frag_lph_cpf`、`recalled=4`）。ただし586秒で
> `GPU FAULT 1/3: the device was lost ... compute
> ci_clampRect_premul_srgb_to_linear_swizzle_grab`（`sha256=e3b0c442...`
> = 空データ）が発生し、593秒でWindowServer/iconservicesagentが
> クラッシュ。924秒にホスト側int3（`image+0x1d75f2a`）で
> `STELA STOPPED code=0x11`。
>
> 開発サイクル短縮のため **`--stop-on-crash`** を追加:
> 最初のGPU FAULT（デバイスロスト）またはゲストプロセスのクラッシュで
> `Stop::Reset(Halt)` し、その場で`pipeline.bin`書き込みも試みる。
> `setup.json` の `options` に `--stop-on-crash` を追加済み。
>
> 新しいローダ: SHA-256
> `f99a02cea24be29f5316cf2c06fe406e49be05c0af63df97644acb1aa7a86fbc`
> （84,896,256 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=f99a02cea24be29f`。旧ローダは
> `target/BOOTX64.EFI.4e575f7f.bak` に退避。
>
> **2026-12-03 10:15 更新**: Boot 85で、ELKの命令ループへの
> プリエンプションが効き、`fixed_frag_lph_cpf` のコンパイルが
> 26,259スライス・147秒で完了（`compiled=9`）。ロック待ちPEの
> park も一部効き、PE1/2が46〜99% idle/haltになった。
> ただし603秒以降、次のジョブ（0x301）が `ran_us=0 slices=0` のまま
> 177秒以上戻らず、ゲストが停止。このループは
> `foreach_inst_in_block` を使わないNIR/LLVM側と見て、
> **NIRの `nir_foreach_instr` 系にも `stela_slice_point()` を追加**した。
>
> 新しいローダ: SHA-256
> `4e575f7f50bad3c4fb33d755eb4a6b47e28b7db48a2c29606977ccbab39e14de`
> （84,896,256 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=4e575f7f50bad3c4`。旧ローダは
> `target/BOOTX64.EFI.fc081d8e.bak` に退避。
>
> **2026-12-03 09:45 更新**: Boot 84で、464秒のコンパイル完了後
> 474〜1064秒まで `GPU JOB STALLED 0x301 ran_us=0 slices=0 locked=true`
> が続き、ELKの1スライスが600秒以上戻らずゲストが完全停止。
> `pipeline.bin` も未書き込みのままだった。
>
> 2点を実装:
> - **ELKのプリエンプション**: `elk_cfg.h` の命令ループで
>   `stela_elk_slice_point()` を呼び、2msでスライスを返す。
>   ホストビルド用の弱い既定は `elk_compiler.c`、強い実装は
>   `gate.rs` の `stela_elk_slice_point`（`slice::allocation_point`）。
> - **ロック待ちPEのpark**: `CompileLock::hold` に `park` フックを追加。
>   ブートPE以外は `MONITOR/MWAIT` でロックワードを待機。
>   ブートPEはpumpに加えて `pipelines::step()` も実行しstoreを書く。
>   `MONITOR/MWAIT` はCPUIDで確認して設定。
>
> 新しいローダ: SHA-256
> `fc081d8e3d9c071e248b44818b44f04dab3042516e6e7086391f3e4ea3d34a0b`
> （84,896,256 B）。USBへ書き込み済み、`setup.json` は
> `stela_version=fc081d8e3d9c071e`。旧ローダは
> `target/BOOTX64.EFI.e2825505.bak` に退避。
>
> **2026-12-03 08:45 更新**: Boot 83で重いコンパイルは完了
> （`compiled=9`、`GPU STORE hits=1`、`miss_us=272s`）したが、
> 515秒で `panic: WDT timeout: CPU 3 failed to respond` が発生し、
> macOSが自動再起動。さらに `PIPELINES not written: the store's
> partition is not open` で **pipeline.bin が保存されず**、
> 次回もコールドコンパイルになっていた。
>
> 原因の一つは `pipelines.rs` の `QUIET_MILLIS=30s`。コンパイル完了の
> 直前に「更新なし」のチェックがあると、次の書き込みが30秒後になり、
> その前にウォッチドッグで落ちるとstoreが失われる。**3秒に短縮**した。
>
> 新しいローダをビルド・USBへ書き込み予定。次の起動では
> `PIPELINES saved ... while running` が出るか、`pipeline.bin` の
> mtimeが更新されるかを確認する。WDT自体は、storeが温まって
> 次の起動で長いコンパイルを回避できれば出ない見込み。
>
> **2026-12-02 21:30 更新**: Boot 80でスライス修正の効果を確認。
> `GPU JOB STALLED` が `ran_us=32s slices=3846` まで進み、
> ゲストは354秒まで生存（以前は276秒で停止）。ただし
> `fixed_frag_lph_cpf` のリフレクションがまだ完了せず、
> `presented_60s=0` のまま（画面は黒）。
>
> 原因は巨大ライブラリ（数十MB）のステージリフレクションで、
> 全体の `LLVMVerifyModule` と `stela_air_inline_calls` を毎回
> 実行していること。コンパイル側で同じ検証/インラインをやり直すため、
> 8MB超のライブラリのステージリフレクションではこの2つを省略する
> 実験を入れた（`air_metadata.c` の `AIR_REFLECT_LAZY_BYTES`）。
>
> 新しいローダ: SHA-256
> `c2d8cebf9400d909c03a0646a3715fef79d6f0dc165638a431874c8ff4e7a009`
> （84,895,232 B）。USBの `EFI/BOOT/BOOTX64.EFI` へ書き込み済み、
> `setup.json` は `stela_version=c2d8cebf9400d909`。旧ローダは
> ホストの `target/BOOTX64.EFI.4eedd9d8.bak` に退避。
>
> 次の起動で見るもの:
> - `GPU COMPILER ... entry="fixed_frag_lph_cpf"` が早く消えるか
> - `GPU JOB STALLED ... ran_us` と `presented_60s`
> - 画面が出るか（出たら次はNIR/NAKコンパイルが次の関門）
>
> **2026-12-02 20:57 更新**: Boot 78/79の再解析で、停止は
> `NewRenderPipeline`（op `0x301`）が `fixed_frag_lph_cpf` の遅延
> リフレクション/NAKコンパイルを待ち続けること、しかもUSBの
> `38cb0fe5` ローダは「待ちジョブを丸ごと実行」版で、そのジョブが
> 1 PEとコンパイルロックを100秒以上占有してゲストを止めていたことを
> 確認。丸ごと実行を撤回し、スライス実行に戻した。さらに
> `GPU JOB STALLED` に `running/queued/locked` を追加し、待ち呼び出しが
> ある間はブートPEもジョブを1スライス進めるようにした。
>
> 新しいローダ: SHA-256
> `4eedd9d8a2eec3aeb2a9909d20c01511d6f0a0711b9def97e6c1a2c2fb2fdd61`
> （84,895,232 B）。USBの `EFI/BOOT/BOOTX64.EFI` へ書き込み済み、
> `setup.json` は `stela_version=4eedd9d8a2eec3ae`。旧ローダは
> ホストの `target/BOOTX64.EFI.38cb0fe5.bak` に退避。
>
> 次の起動で見るもの:
> - `GPU JOB STALLED ... running=true/false queued=N locked=true/false`
> - スライスが進むか（`ran_us`/`slices` の増加）
> - `fixed_frag_lph_cpf` のコンパイルが数分で終わるか
>
> **2026-12-02 20:15 更新**: Boot 77の解析で、WindowServerの
> `NewFunction`（op `0x103`）が待つ遅延ジョブが**完了せず**、
> 1スライスが5〜6秒・170秒以上経過しても終わらないことを確認。
> 診断を追加して再ビルドした（SHA-256
> `38cb0fe56571cd1f...`、84,894,720 B）。USBの
> `EFI/BOOT/BOOTX64.EFI`へ書き込み済み、`setup.json`は
> `stela_version=38cb0fe56571cd1f`。旧ローダは
> `target/BOOTX64.EFI.aa26a7c0.bak`に退避。
>
> 追加した診断:
> - `GPU COMPILER ... entry="..."`（遅延中リフレクションの関数名）
> - `GPU JOB STALLED operation=... waited_ms=... ran_us=... slices=...`
> - `GPU JOBS` は待ちジョブがある間も毎回出力
> - 待ち呼び出しがある間はBusyプロセッサの間隔制限を解除
>
> 次のログで `entry=` の関数名と `ran_us` の増加を見て、
> 「遅いだけ」か「実質無限ループ」かを判定する。

>
> **2026-12-02 19:21 更新**: `i2i16`（op=246）に続き、
> `unpack_32_2x16_split_x/y`（op=418）と`pack_32_2x16_split`もvec4
> バックエンドへ実装（Mesa `45c4dbc7`）。新しい`stela-dist.efi`
> （81MB、SHA-256 `aa26a7c0e34f1a93...`）をUSBの
> `EFI/BOOT/BOOTX64.EFI`へ書き込み済み。`setup.json`も
> `stela_version=aa26a7c0e34f1a93` / `stela_release=0.6.2` に更新。
> 旧ローダはホストの`target/BOOTX64.EFI.0.6.2-4028f891.bak`
> （19:00版）と`target/BOOTX64.EFI.0.6.1.bak`に退避。USBはアンマウント済み。
>
> 19:00版のログでは、バックライトは`[177.970] GPU panel backlight:
> re-applied 872 of 872`で正常に再適用されていた。その後の
> `HASVK ALU unimplemented op=418`でホストが停止し、電源断したため
> 画面が消えていた。
>
> `stambha update`は`sudo`の対話認証が必要でこの環境から実行できなかった
> ため、マウント済みFATへ旧ローダを退避してから直接置換した。

作業を中断した時点の状態と、再開手順です。

## 対象

- 機種: Toshiba / Intel Core i5-4200U / **Intel HD Graphics 4400 (Gen7.5, 8086:0a16)**
- 目的: macOSが`i2i16`で停止しないよう修正した`stela.efi`をUSBへ書き込む
- ブランチ: `haswell-port`
- USB:
  - ディスク: `/dev/sda`
  - EFI: `/run/media/dino/53E4-4643`
  - STELA: `/run/media/dino/STELA`

## 修正内容（完了）

Mesaのhasvk (ELK) vec4バックエンドが`nir_op_i2i16`/`u2u16`を実装しておらず、
`HASVK ALU unimplemented op=246` → `16 %457 = i2i16 %35` → `int3`で
system engineごと停止していました。

- ファイル: `third_party/mesa/src/intel/compiler/elk/elk_vec4_nir.cpp`
- 修正: `i2i16`/`u2u16`をFS側と同じ`MOV`として実装
- Mesaコミット: `c7a9302d`
- パッチシリーズ: `third_party/patches/mesa/0061-narrow-a-32.patch`

## 完了しているビルド

- LLVM: `target/gpu/nvk/libstela-llvm.a`（1416オブジェクト）
- sysroot: `target/gpu/nvk/sysroot/lib/{libc.a,libc++.a}`
- NVK (nouveau): `target/gpu/nvk/libstela-{nvk,vulkan}.a`（589オブジェクト）
- `.tools/gpu`のPython venv: 旧パスshebangを修正済み（`meson 1.11.2`起動確認済み）

## 中断したところ

- Mesaを`nouveau,intel_hasvk,amd`構成で再ビルド中に停止
- `target/gpu/nvk/build`の生成物は424/424まで完了、オブジェクトのコンパイル途中
- `stela.efi` / `stambha`は未生成
- USBは**未書き込み**

## 再開

いちばん簡単な方法:

```sh
cd /home/dino/stambha-recovered
./resume-haswell-build.sh
```

USBまで書き込む場合（USBを挿したまま）:

```sh
./resume-haswell-build.sh --write-usb /run/media/dino/STELA
```

手動で実行する場合:

```sh
set -e   # a failed build must not reach `stambha update` with an older binary
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="$PWD/target"
export STELA_VULKAN_AMD=1
export STELA_VULKAN_INTEL_HASVK=1
unset STELA_RELEASE STELA_VULKAN_INTEL STELA_VULKAN_SWRAST CLANG CXX

cargo xtask gpu nvk --jobs 8
cargo xtask dist
./target/release/stambha update /run/media/dino/STELA
```

## 注意

- **`STELA_VULKAN_INTEL=1`を追加しない**: ANVとhasvkは共通の
  `stela_anv_nir_options.o`を共有するため、同時にリンクできません。
  Haswellでは`intel_hasvk`だけを使います。
- **`STELA_RELEASE`を設定しない**: テストイメージには`nvk,amdgpu,intel`
  feature（Intel/AMDの非リリースポート）が必要です。
- **`CLANG`/`CXX`を設定しない**: 現在のGPUツールチェーン指紋は
  `/usr/bin/clang`。変更すると`target/gpu`が削除され、LLVMのフルビルド
  （約1.5時間）が再実行されます。
- **`cargo xtask gpu fetch --force`を実行しない**: submoduleをリセットして
  `third_party/patches/mesa` を再適用します。export済みのパッチは復元されますが、
  exportしていないコミットや作業ツリーの編集は失われます。
- `third_party/patches/mesa/`と`third_party/mesa`は作業ツリー上で変更あり
  （export済み）。`git checkout -- third_party/patches`や`git clean`で
  消さないでください。
- `meson`が`ENOENT`で失敗したら、`.tools/gpu`のvenv shebang修正を再実行
  してください（`resume-haswell-build.sh`が自動で行います）。
- bindgenが`xf86drm.h` not foundで失敗したら、Mesa構成が参照する
  `/tmp/stela-libdrm-src`のシンボリックリンクが消えています。
  `resume-haswell-build.sh`が毎回`third_party/libdrm`へ張り直します。

## 完了確認

GPUビルド後、以下が`nouveau / intel_hasvk / amd`になっていることを確認:

```sh
cat target/gpu/nvk/vulkan-drivers
```

`stambha update`後のUSBのログ:

```sh
./target/release/stambha log
# または
# /run/media/dino/53E4-4643/EFI/stela/boot.log
```

次の起動で`HASVK ALU unimplemented`が出なければ、今回の停止は解消です。
別のop番号が出た場合は、その番号とNIR命令がログに残るので同じ要領で追加できます。
