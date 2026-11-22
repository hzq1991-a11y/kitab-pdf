# kitab-pdf —— 替换 kitab 的 PDF 内核（P1 进行中）

这是 `pdf/pdf.md` 路线 B 的代码落地。当前只有 `kitab-hep` 可用（HEP 容器 + 场景解码），
`kitab-pdf-scene` 还是空壳（P2 填 hayro `Device` 实现）。

```
crates/kitab-hep       HEP 容器 v1-v4 + codec 0-3 + 场景段（clip/draw-runs/raster/manifest）
crates/kitab-hep-cli   `hep` 命令行：info / names / verify / scene
crates/kitab-pdf-scene PDF → 场景（P2 占位）
```

## 状态

| 模块 | 状态 | 证据 |
|---|---|---|
| 容器解析 + 校验（头、index CRC、entry、payload、逐 chunk CRC） | 完成 | 32 个单测；`hep verify` 对 4 个真实 `.hep` 全 OK |
| codec 0/1（stored / zlib） | 完成 | 真实样本 |
| codec 2/3（palette / int-varint） | 完成 | 单测（无真实样本：writer 只产出 codec 0/1） |
| codec 4（connected-paths） | **未实现**（返回 `UnsupportedCodec`） | 需要 v4 样本；语义见 spec 02 §4.5 |
| `manifest.json` | 完成（只建模校验需要的字段） | 4 个样本 |
| `clip-paths.d512` | 完成（varint 增量列） | 07 样本 bbox = A4 内 56..539 × 56..786 pt |
| `draw-runs.varint` | 完成 | 10 样本: Raster/Text/Raster，span 53 |
| `raster-layers.varint` | 完成（含 atlas cell / shared / byte-shuffled 矩阵） | 10 样本矩阵解出 A4 缩放 |
| `paint-graph` / `text/*` / `lod-*` / JPX / JBIG2 | 未开始 | P1 后续 |

## 命令

```powershell
cargo test                       # 单测 + 真实样本回归（样本在 ../../spike/hep，缺失则跳过）
cargo run --release --bin hep -- info   ..\spike\hep\01-text-outline-parsed-data.hep
cargo run --release --bin hep -- scene  ..\spike\hep\10-scanned-and-images-parsed-data.hep
cargo run --release --bin hep -- verify ..\spike\hep\*.hep
```

`scene` 会打印 manifest 计数、clip 的边数与 bbox、draw run 的种类分布、raster 层的
尺寸/页号/矩阵，用来和 HEPR 自己的渲染结果对拍。

## 约定

- `#![forbid(unsafe_code)]`；所有失败都是 `HepError`，不 panic（`Reader` 做边界检查）。
- 任何 section 解码后必须**恰好**消费完 payload，多余字节算错误（`expect_end`）。
- 解码出的计数必须与 `manifest.json` 的描述符一致，否则拒绝。
- 版本锁定：`hayro*` 0.9.0、`vello_cpu` 0.3（`kitab-pdf-scene` 会用）。

## 与上游的关系

- 格式权威是 `@soadzoor/hepr` 发行包里的 `dist/bundler/*.js`（带注释、有硬校验），
  不是 `HEP_CONTAINER.md` 的文字描述；两者冲突时以 JS 为准（见 `pdf/specs/03-hep-scene.md` §9.2）。
- 本项目 AGPL-3.0-or-later（fork kitab 的壳，后续接 `kitab-mupdf` 做回退）。
