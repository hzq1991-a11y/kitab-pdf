# kitab-pdf — 替换 kitab 的 PDF 内核（P1 进行中）

这是 `pdf/pdf.md` 路线 B 的代码落地：HEP 归档读取器 + CPU 渲染后端，后续用 hayro 做
原生 PDF → 场景（P2），并把渲染结果接到 GPUI。

```
crates/kitab-hep        HEP 容器 v1–v4、codec 0–3、场景段（clip / draw-runs / raster / paint-graph / text / lod 索引）
crates/kitab-render-cpu 场景 → 位图（vello_cpu 0.3），按页出 RenderPlan
crates/kitab-hep-cli    `hep` 命令行：info / names / verify / scene / render
crates/kitab-viewer     GPUI 单页查看器：HEP -> 位图 -> RenderImage（首帧里程碑）
crates/kitab-pdf-scene  PDF → 场景（P2 占位，接 hayro `Device`）
```

## 状态

| 模块 | 状态 | 证据 |
|---|---|---|
| 容器解析 + 校验（头、index CRC、entry、payload、逐 chunk CRC） | 完成 | 45 个单测；`hep verify` 对 4 个真实 `.hep` 全 OK |
| codec 0/1（stored / zlib） | 完成 | 真实样本 |
| codec 2/3（palette / int-varint） | 完成 | 单测（真实发行包只产 codec 0/1） |
| codec 4（connected-paths） | **未实现**（返回 `UnsupportedCodec`） | 需要 v4 样本；语义见 spec 02 §4.5 |
| `manifest.json` | 完成（建模到渲染所需字段） | 4 个真实样本 |
| `clip-paths.d512` | 完成 | 07 样本 bbox = A4 内 56..539 × 56..786 pt |
| `draw-runs.varint` | 完成 | 10 样本 3 runs，span 53 |
| `raster-layers.varint` | 完成（atlas cell / shared / 字节打乱矩阵） | 10 样本解出 `a=595.002, d=-841.639`（A4 + y 翻转） |
| `paint-graph.varint` | 完成（含 repeated group 展开） | 3 个 HEPR 自产夹具 + 5 个 oracle 测试 |
| `text/*`（instances、ef 预测、字形段、颜色、meta） | 完成 | 与 HEPR 自己的解码器逐值对齐：61,235 个 origin 最大误差 < 1e-3 |
| `lod-vector` / `lod-text` 索引 | 解析 + 校验（载荷不解码，见 §LOD） | 02 样本 v4 向量索引、01 样本文本索引 |
| 渲染：文本页 | 完成 | `hep render` 出 1191×1684 PNG，与 hayro 参考渲染同版式；release 下 A4@2x 全页 5.0 ms、512 px 分块并行 7.0 ms（debug 306 ms，勿用 debug 判断容量） |
| `textures/fill-*`（路径元数据 + q16dc 段） | 完成 | 03-forms 样本：10 条路径 / 64 段，字段颜色与透明度正确 |
| 渲染：填充 | 完成 | `hep render` 出表单页（字段底色、勾选、单选点）；A4@2x 2.7 ms |
| `textures/stroke-*` + `geometry/stroke-*`（端点列 + bitset/style/ctrl 预测） | 完成 | 03-forms：字段边框、勾选框、单选圆全部出现 |
| 渲染：光栅图（WebP/PNG/1-bit） | 完成 | 10-scanned：1240×1754 扫描页 + 300×200 掩膜层，与 hayro 参考同图 |
| GPUI 首帧 | 完成：`crates/kitab-viewer`（HEP → vello_cpu → `RenderImage` → 窗口） | `pdf/spike/results/gpui-first-frame-bgra.png`、`gpui-text-page2.png` |

## 命令

```powershell
cargo test                        # 68 个测试（单测 + 真实样本回归；样本在 ../../spike/hep，缺失则跳过）
cargo run --release --bin hep -- info  ..\spike\hep\01-text-outline-parsed-data.hep
cargo run --release --bin hep -- scene ..\spike\hep\10-scanned-and-images-parsed-data.hep
cargo run --release --bin hep -- render ..\spike\hep\01-text-outline-parsed-data.hep --page 0 --scale 2 --out page.png
```

`render` 当前输出一页 PNG；P1 的目标是同一份 `RenderPlan` 直接喂 GPU 后端与 GPUI。

## LOD

`lod-vector` / `lod-text` 是**缓存**：HEPR 读失败只 `console.warn`，现场重建。我们的渲染器
从场景自己生成 LOD（spec 09 的 `RenderPlan`），所以本阶段只解析索引 JSON、校验版本与计数
一致性，不解码残差载荷（决策 D10）。要做"和 HEPR 的 LOD 逐级对比"时再实现，属 P3 质量任务。

## 约定

- `#![forbid(unsafe_code)]`；所有失败都是 `HepError`，不 panic（`Reader` 做边界检查）。
- 每个 section 解码后必须**恰好**消费完 payload，多余字节算错误（`expect_end`）。
- 解出的计数必须与 `manifest.json` 的描述符一致，否则拒绝。
- 坐标约定：页空间 y 向上、页矩形来自 `scene.pageRects`；设备变换在 `device_transform` 里翻转 y。
- 版本锁定：`hayro*` 0.9.0、`vello_cpu` 0.3（GPU 后端上 wgpu 时再评估）。

## 与上游的关系

- 格式权威是 `@soadzoor/hepr` 发行包里的 `dist/bundler/*.js`（带注释、有硬校验），
  不是 `HEP_CONTAINER.md` 的文字描述；两者冲突时以 JS 为准（见 `pdf/specs/03-hep-scene.md` §9.2、决策 D9）。
- 文本段的逐字段说明在 `docs/hep-text-lod-format.md`（从 JS 逐行提取）。
- 本项目 AGPL-3.0-or-later（fork kitab 的壳），后续接 `kitab-mupdf` 做写路径与回退。

## P2 里程碑：原生 PDF（2026-11-22）

`crates/kitab-pdf-scene` 用 hayro 0.9 的 `Device` 把 PDF 页编译成中性的 `PageScene`
（fill / stroke / glyph outline / image / clip / group），`kitab-render-cpu::native` 直接
栅格化 —— **不再需要 HEPR CLI 预转 `.hep`**。

| 命令 | 作用 |
|---|---|
| `hep render-pdf <pdf> --page N --scale S --out p.png` | 原生 PDF 出图（另有 `--items` 打印图元） |
| `hep compare-pdf <pdf> --page N --scale S` | 与 `hayro::render` 逐像素比对（mean / over8 / over32） |
| `kitab-viewer <pdf 或 hep>` | 两种源共用同一个窗口路径 |

实测（scale 1，对比 hayro 自己的光栅器）：

| 夹具 | 图元 | mean_abs | over32 |
|---|---|---|---|
| 11-form-two-pages p1 | 31 | 0.037 | 0.03% |
| 07-unicode-rtl p0 | 198 | 0.845 | 0.93% |
| 01-text-outline p0 | 1,825 | 2.028 | 1.80% |
| 10-scanned-and-images p0 | 3 | 2.355 | 1.85% |
| 02-mixed-page-sizes p0（纯矢量） | 39 | 0.050 | 0.04% |

差异集中在文字与图像的抗锯齿边缘（我们填未 hint 的轮廓，hayro 会 hint）。`crates/kitab-render-cpu/tests/native_parity.rs`
把这组数字固化成回归门禁。
## P1.5 原型：连续滚动 + 瓦片复用（2026-11-22）

`kitab-viewer` 改成单滚动容器的连续阅读器：页面纵向排列，每页由 512 px 瓦片拼成，
只栅格化可见页 ±1 的瓦片；瓦片按 `(page, scale, column, row)` 缓存，字节上限 384 MB，
超出按插入顺序淘汰；缩放会换 key（旧瓦片自然失效并清空）。

- 瓦片与整页**逐像素一致**：`crates/kitab-render-cpu/tests/native_tiles.rs` 断言
  `render_scene_region` 的三个瓦片与 `render_scene` 同区域逐点相等（容差 2）。
- 证据：`pdf/spike/results/gpui-scroll-3.png`（A4@1x 的 2×2 瓦片拼页，标题与正文完整）。
- 命令：`kitab-viewer <pdf|hep> --scale S --page N`；键位 `j/k/PageUp/PageDown` 滚动、`+/-` 缩放、`g/G` 首末页。
- 未验证：键盘滚动在本会话里没能确认按键送达（DSH 窗口抢焦点，截图只能拍到前台窗口）；瓦片复用与可见页选择逻辑本身已由上面的逐像素测试与缓存实现覆盖。
## kitab-ui 集成层：`crates/kitab-engine-pdf`（2026-11-22）

`kitab-ui` 不是直接调 MuPDF，而是通过 `kitab_ui::engine::DocEngine`（open / render / set_generation / links / find / page_chars / close）。所以集成点是**实现这个 trait**，而不是改 `reader.rs`。

- `PdfSceneEngine`：打开（含密码）→ `DocInfo`（页数、每页 pt 尺寸）→ `render(RenderRequest)`，把 `tile: Option<TilePx>` 换算成页空间区域交给 `render_scene_region`，输出 `Bitmap`（BGRA、预乘、top-down、白纸底）——正是 UI 期望的布局。文本/表单/注释/写回尚未实现，按 trait 默认返回空或 "not supported"，UI 已能处理。
- `RoutingEngine<F: DocEngine>`：按扩展名把 `.pdf` 路由到 `PdfSceneEngine`，其余交给原来的 MuPDF 引擎；句柄用高位标记区分，避免冲突。app 侧改动只有一行：把 `MupdfEngine::new(..)` 换成 `RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(..))`。
- 验证：`crates/kitab-engine-pdf/tests/engine.rs` 通过 trait 本身调用——40 页、页尺寸 595×842、整页渲染非空、256×256 瓦片与整页左上角逐像素一致、过期 generation 返回 `Ok(None)`。3 个测试全绿。

**环境限制**：完整 `kitab` 可执行还要编 MuPDF，`mupdf-sys 0.8` 的 `bin2coff.targets` 在本机沙箱里报
`MSB4175: 未能从程序集 Microsoft.Build.Tasks.v4.0 加载任务工厂 XamlTaskFactory。客户端没有所需的特权。`
（.NET 4.0 任务要求中等完整性令牌）。所以"在 kitab-ui 里滚动 PDF"这一步停在这：引擎与路由已按 UI 的真实接口编译并通过测试，
但把它塞进 `kitab.exe` 需要一次非沙箱的 MuPDF 构建。`kitab-ui` 本身（不依赖 MuPDF）已在本工作区编过，gpui 通过 `[patch.crates-io]` 指向 kitab 的 vendored 补丁版。
## kitab-ui 端到端（2026-11-22，`crates/kitab-pdf-app`）

`kitab-pdf-app` 是**真正的 kitab-ui 壳**（标签栏、Contents 侧栏、阅读器、滚动、瓦片缓存全用 kitab-ui 自己的代码）配
`PdfSceneEngine`，不链接 MuPDF。用法：`kitab-pdf-app <file.pdf>`。

- 证据：`pdf/spike/results/kitab-ui-pdf-engine-pw.png`（打开 01-text-outline，第 1 页、"Chapter 1"、正文、
  "This document has no contents list."）；`kitab-ui-pdf-wheel.png`（滚轮连续滚动到页中部）。
- 引擎侧补充了 `KITAB_PDF_TRACE=<file>` 环境变量：每收到一次渲染请求就往该文件追加
  `page=… scale=… rotation=… tile=…`，便于核对 UI 到底要什么。实测打开后是 `page=0..2 scale≈2.2 tile=None`
  （整页请求，瓦片尚未触发）。
- **深缩放瓦片已验证**：A4 在 kitab 的最高倍率 6.4 只有 20.5 MPix，永远到不了 40 MPix 的瓦片阈值，
  所以专门造了一张 A0 海报夹具（`pdf/spike/fixtures/a0-poster.pdf`，2384×3370 pt，手写 PDF，无压缩流）。
  在 kitab-ui 里放大到 6.4 倍（329 MPix）后：`KITAB_PDF_TRACE` 显示引擎收到 `tile=Some(TilePx{512,512})`
  请求，窗口里是**清晰的字形边缘**而不是 1.4 倍替身图的模糊图（见 `pdf/spike/results/kitab-ui-a0-zoomed.png`
  与 `kitab-ui-a0-zoomed-pan.png`），滚动时内容连续。
- 引擎侧为此做了两件事：瓦片区域渲染后按 `tile.w/h` **精确裁齐**（区域换算会差 1 px，UI 是按固定偏移
  直接贴图、不会缩放）；`tests/engine.rs` 新增"4 倍下偏移瓦片与整页裁剪逐点一致"的用例。
## 同页回退（D14，2026-11-22）

PDF 引擎按页决定归属：`PdfSceneEngine` 在打开时扫描每页 `/Annots`，只把含 `/Subtype /Widget` 的页标为
"需要回退"（链接注释不算）。`RoutingEngine::render` 遇到这类页时，懒打开同一文件到 MuPDF 引擎并用它渲染该页；
其余页仍由 hayro 场景渲染。回退打不开就静默退回，页面至少有正文。

假引擎测试：`crates/kitab-engine-pdf/tests/engine.rs`
- `annotated_pages_go_to_the_fallback_engine`：03-forms 第 0 页（7 个 widget）→ 假引擎的 4×4 标记图；
- `plain_pages_stay_with_the_pdf_engine`：01-text-outline 第 0 页 → 我方 595×842，且假引擎连 open 都没发生。
## 渐变/着色（2026-11-22）

PDF 的 `sh` 着色按 hayro 自己的做法处理：用 `EncodedShadingPattern::sample_texture` 在**页空间包围盒**上采样成 RGBA 纹理，
再把纹理当作路径的 image paint（`kitab-render-cpu` 为此让 `Paint::Image` 也能填充路径，不只是画矩形）。
`gradient-test.pdf`（手写轴向 + 径向着色）与 `hayro::render` 的对比：mean_abs **0.173**、over8/over32 **0.00%**。
网格着色与函数着色同走这条纹理路径，所以不再需要按类型分支；纹理边长上限 2048，避免整页网格分配过大。
## 软遮罩与透明组（2026-11-22）

`push_transparency_group` 收到 `SoftMask` 时，把 `mask.interpret` 的结果录成嵌套 `MaskScene`（亮度/alpha），
渲染器按设备尺寸光栅化并用 `vello_cpu::Mask` 施加，`PopMask` 复位。透明组本身走 `push_layer/pop_layer`，
同组内重叠不再二次变暗。单测见 `crates/kitab-render-cpu/tests/native_scene.rs::a_soft_mask_modulates_what_follows`。
PDF 级对照：`smask-luminosity.pdf` / `smask-alpha.pdf` 与 `hayro::render` 的 mean_abs 都是 **0.000**，
`crates/kitab-render-cpu/tests/soft_mask_parity.rs` 固化了这两条对照。关键细节：mask 的 Form 必须自带
`/Group << /S /Transparency /CS ... >>`，否则 hayro 把整条 `/SMask` 解析成 `None`（参考渲染会画成未遮罩）。
## 性能基准（2026-11-22）

`cargo test --release -p kitab-engine-pdf --test bench -- --nocapture` 输出编页/整页/瓦片/引擎四条时间。最近的数字（5 次中位数）：

| 夹具 | 图元 | 编页 | 场景@2x | 4x 瓦片 | 引擎@2x |
|---|---|---|---|---|---|
| 01-text-outline | 1825 | 0.93 | 4.41 | 0.29 | 5.07 |
| 03-forms | 167 | 0.27 | 2.44 | 0.11 | 3.14 |
| 07-unicode-rtl | 198 | 9.56 | 2.56 | 0.18 | 1.61 |
| 10-scanned-and-images | 3 | 6.18 | 11.90 | 5.52 | 12.09 |
| a0-poster | 50 | 0.06 | 38.24 | 0.08 | 39.74 |

要点：整页渲染现在直接写进 `Bitmap` 缓冲（`native::render_into`），零拷贝；场景按页 LRU 缓存 4 页；整页上限 2400 万像素。

## CPU 多线程 / SIMD / GPU 完成页缓存（2026-12-02，D34）

- **CPU 多线程**：`vello_cpu` 开 `multithreading`，进程级复用同一个 `RenderContext` 线程池；自动上限
  **4 worker**（本机 8P+16E 实测最优），小页/瓦片串行，`items >= 100k` 的复杂大页保持串行
  （233k 图元：串行 283.7 ms，强制 4 worker 358 ms）。`KITAB_PDF_CPU_THREADS=1` 可强制串行参考路径。
  软遮罩上下文归还前做一次 1×1 空 raster，释放上游 bucketer 延迟持有的整页 mask。
- **SIMD**：`crates/kitab-render-cpu/src/pixels.rs`，运行时 AVX2 → SSE2 → scalar；整数预乘保持
  `(c*a+127)/255` 精确等价，通道交换 32-bit lane，灰度对比度走 256 项 LUT（近灰仍走原 f32 公式）。
  24 MP 实测：预乘 23.582→8.998 ms、通道交换 17.251→5.241 ms、对比度 269.558→11.648 ms。
- **GPU 完成页缓存**：按 doc/page/精确 scale/rotation/tile/对比度缓存 256 条**元数据**；纹理仍由
  `GpuRenderer` 持有，命中要同时匹配 handle + 全局唯一 token；release/reaper/clear/close 清索引。
  ZZZ4 第 7 页重复请求 187 ms → **0.0014 ms**，28 次命中 0 次额外真实 draw、0 回读。
- 基准与证据：`examples/{cpu_bench,pixel_bench}.rs`、`examples/cache_probe.rs`，报告在
  `pdf/spike/results/{cpu-parallel-final,pixel-simd,gpu-cache}-20261202.txt`。