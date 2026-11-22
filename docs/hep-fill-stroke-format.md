# HEP v9–v16 — FILL and STROKE primitive sections

Read-only format spec for `kitab-hep::scene`. Derived from the shipped `@soadzoor/hepr` `dist/bundler/*.js`. The three "scene" files (`hepSceneSections.js`, `hepReader.js`, `hepWriter.js`) only *transport* fills and strokes; the record channel layout is defined by the producer (`emitFilledPathFromPath`) and the consumer (`getScenePrimitive`) cited inline. All line numbers are for the files as read.

## 0. Conventions
- Little-endian throughout. `f32` = binary32 LE, `f64` = binary64 LE. "varint" = unsigned LEB128 (`writeVarUint32`, `ByteWriter (parsedDataVarint.js:83)`); "zigzag" = `u = v < 0 ? -v*2-1 : v*2` (`zigzagEncode32 (parsedDataVarint.js:33)`).
- Every texture entry declares `channels: 4` (literal at `hepWriter.js:251`), so an item is always a `vec4`.
- Sections are found by **name**, not position: `textureByName.set(name, entry) (hepReader.js:375)`; the array order is fixed by `buildTextureExportEntries (hepWriter.js:734)`.
- Logical item count = `manifest.textures[].logicalItemCount`. Byte size comes from `logicalFloatCount` / `componentType` / `columnByteLengths` — **never** from `width`/`height` (§6 trap 21).
- Load pipeline: `loadSceneFromHepInternal (hepReader.js:307)` → `readTexture (hepReader.js:377)` → `readTexturePayloadAsFloat32 (hepShared.js:583)`. `readTexture` slices to `logicalFloatCount` and throws only when the payload is shorter (`hepReader.js:393-399`); `logicalItemCount` falls back to `floor(logicalFloatCount/4)` (`hepReader.js:397`).

## 1. Section inventory
`scene.*` counts are `manifest.scene.*`; texture entries live in `manifest.textures[]`, except the stroke geometry trio which lives in `manifest.strokeGeometry` (`hepWriter.js:106-113`, `176`).

| name (manifest key) | archive entry | logical items | channels (f32 unless stated) |
|---|---|---|---|
| `fill-path-meta-a` | `textures/fill-path-meta-a.f32` / `.f32cm` | `scene.fillPathCount` | `[segFirst, segCount, minX, minY]` |
| `fill-path-meta-b` | `textures/fill-path-meta-b.f32` | `scene.fillPathCount` | `[maxX, maxY, r, g]` |
| `fill-path-meta-c` | `textures/fill-path-meta-c.f32` | `scene.fillPathCount` | `[fillRule, hasCompanionStroke, b, alpha]` |
| `fill-primitives-a` | `textures/fill-primitives-a.q16dc` | `scene.fillSegmentCount` | u16 → `[x0, y0, x1, y1]` (line: end, quad: control) |
| `fill-primitives-b` | `textures/fill-primitives-b.q16dc` | `scene.fillSegmentCount` | u16 → `[x1, y1, type, 0]`, `type` 0 line / 1 quad |
| `stroke-styles` | `textures/stroke-styles.f32` | `scene.segmentCount` | `[halfWidth, r, g, b]` |
| `strokeGeometry.endpointsFile` | `geometry/stroke-endpoints.csq16` | `segmentCount` | 4 varint columns (§2.5) |
| `strokeGeometry.metaFile` | `geometry/stroke-meta.bin` | `segmentCount` | bitset + u16 style words + ctrl varints |
| `strokeGeometry.clipBoundsFile` | `geometry/stroke-clip-bounds.f32` | `clippedSegmentCount` | `[minX, minY, maxX, maxY]`, sparse |
| `gradient-fill-path-meta-a` | `.f32` | `scene.gradientFillPathCount` | `[segFirst, segCount, minX, minY]` |
| `gradient-fill-path-meta-b` | `.f32` | 〃 | `[maxX, maxY, 0, 0]` |
| `gradient-fill-path-meta-c` | `.f32` | 〃 | `[0, 0, 0, alpha]` |
| `gradient-fill-paint-meta` | `.f32` | 〃 | `[gradientIndex, maskGradientIndex, paintOrder, pageIndex]`, `-1` = none |
| `gradient-fill-primitives-a/b` | `.q16dc` | `scene.gradientFillSegmentCount` | same as `fill-primitives-*` |
| `gradient-stroke-run-meta-a` | `.f32` | `scene.gradientStrokeRunCount` | `[segFirst, segCount, gradientIndex, maskGradientIndex]` |
| `gradient-stroke-run-meta-b` | `.f32` | 〃 | `[paintOrder, pageIndex, 0, 0]` |
| `gradient-stroke-endpoints` / `-primitive-meta` / `-primitive-bounds` / `-styles` | `.f32` | `scene.gradientStrokeSegmentCount` | same layouts as `endpoints` / `primitiveMeta` / `bounds` / `stroke-styles` |
| `gradient-meta-a … -e` | `.f32` | `scene.gradientCount` | §2.6; `textures/gradient-lut.rgba` = 1024 × `gradientCount` × 4 B RGBA8 |

## 2. Binary layout
### 2.1 Texture envelope — three physical forms
`packTextureForZip (hepShared.js:438)` chooses one; `componentType` is authoritative, the suffix is a hint.

- **A. `float32` + `interleaved` → `.f32`**: raw `itemCount*4` f32, item-major (`(i*4 + c)*4`). Reader: `new Float32Array(fileBuffer)` after `fileBuffer.byteLength % 4 === 0` (`hepShared.js:615`). No header.
- **B. `float32` + `channel-major` → `.f32cm`**: 4 planes, `(c*itemCount + i)*4` (`encodeChannelMajorFloat32 (parsedDataEncoding.js:73)`); `byteLength % 16 === 0` enforced (`parsedDataEncoding.js:96`), `itemCount = fileFloats/4`.
- **C. `uint16-range-delta-columns` → `.q16dc`**: manifest carries `quantizationMin[4]`, `quantizationMax[4]`, `columnByteLengths[4]`; payload = four columns concatenated in channel order, each `itemCount` zigzag varint deltas of u16 values, `prev = 0` per column:

```
q[i]   = (q[i-1] + zigzag_decode(varint)) & 0xFFFF        // decodeU16DeltaColumnInto (parsedDataVarint.js:264)
value  = min[c] + (q[i] / 65535) * (max[c] - min[c])      // decodeRangeUint16 (parsedDataVarint.js:56)
```

Checks in `decodeUint16RangeDeltaColumns (hepShared.js:627)`: lengths are integers ≥ 0 (`:632`), `Σlengths === bytes.length` (`:635`), and each column must end exactly at its declared bound (`if (o !== byteEnd) throw`, `parsedDataVarint.js:279`). `itemCount` here is `entry.logicalItemCount` (`hepShared.js:630`), not the scene count.

Range derivation (writer `encodeUint16NormalizedRange (hepShared.js:508)`): per channel over **all** items; non-finite samples are skipped while scanning (`:516`), an all-non-finite channel becomes `min = max = 0` (`:524-528`); `encodeRangeUint16` stores `round(clamp01((v-min)/range) * 65535)` and returns `0` when `|range| <= 1e-20` (`parsedDataVarint.js:46-55`), which decodes back to exactly `min` (`:56-62`).

### 2.2 `fill-path-meta-a` / `-b` / `-c`
One record per fill path, 3 × vec4 f32 (48 B/record). Single producer (`emitFilledPathFromPath (nativeContentCompiler.js:5102)`):

```js
metaA.push(segmentStart, primitiveCount, visibleBounds.minX, visibleBounds.minY);   // nativeContentCompiler.js:5213
metaB.push(visibleBounds.maxX, visibleBounds.maxY, colorR, colorG);                 // nativeContentCompiler.js:5214
metaC.push(fillRule, hasCompanionStroke ? 1 : 0, colorB, alpha);                    // nativeContentCompiler.js:5215
```

`fillRule` 0 = nonzero, 1 = even-odd (`FILL_RULE_NONZERO/EVEN_ODD`, `nativeContentCompiler.js:142-143`). Bounds are **clip-intersected** (`visibleBounds = clipBounds ? intersectBounds(clipBounds, localBounds) : localBounds`, `:5201`), i.e. culling boxes. Layout is corroborated by the loader's bounds fallback: `minX = metaA[offset+2]`, `minY = metaA[offset+3]`, `maxX = metaB[offset]`, `maxY = metaB[offset+1]` (`hepReader.js:950-953`). **The loader performs no other check on these three sections** — only a length trim (§6 trap 10).

### 2.3 `fill-primitives-a` / `-b`
`fillSegmentCount` segments, vec4 each, in the §2.1-C envelope:

```js
segmentsA.push(x0, y0, x1, y1);  segmentsB.push(x1, y1, FILL_PRIMITIVE_LINE, 0);        // nativeContentCompiler.js:5115-5116
segmentsA.push(x0, y0, cx, cy);  segmentsB.push(x1, y1, FILL_PRIMITIVE_QUADRATIC, 0);   // nativeContentCompiler.js:5126-5127
```

`FILL_PRIMITIVE_LINE = 0`, `FILL_PRIMITIVE_QUADRATIC = 1` (`nativeContentCompiler.js:140-141`). Segments of a path are contiguous `[segFirst, segFirst+segCount)`, chained start→end; a subpath is closed by an explicit extra line segment (`closeSubpath`, `:5133-5141`). Cubics are flattened to quads at emit time (`:5172`) — quads are the only curve primitive in the file.

### 2.4 `stroke-styles`
`segmentCount` vec4 f32, envelope A or B. ch0 = **half** width, ch1..3 = sRGB in `[0,1]`:

```js
color = [styles[first + 1], styles[first + 2], styles[first + 3]];   // scenePrimitives.js:329
strokeWidth: 2 * scene.styles[i]                                     // scenePrimitives.js:372
maxHalfWidth = Math.max(maxHalfWidth, styles[i * 4]);                // hepReader.js:1318
```

No alpha/cap/join/miter/dash channel exists (§5). Loader: required when `segmentCount > 0` (`hepReader.js:475`), then trimmed (`hepReader.js:532`); no count equality check.

### 2.5 Stroke geometry — `geometry/stroke-endpoints.csq16` + `geometry/stroke-meta.bin`
Descriptor `manifest.strokeGeometry` (`parseStrokeGeometrySection (hepReader.js:140)`), not in `manifest.textures`:

| key | type | meaning |
|---|---|---|
| `endpointsFile` / `metaFile` | string | the two sections above |
| `segmentCount` / `curveCount` | int ≥ 0 | segments / segments with `isQuad = 1` |
| `quantizationMin` / `quantizationMax` | 4 numbers | ranges for `[startX, startY, endX, endY]` |
| `ctrlQuantizationMin` / `ctrlQuantizationMax` | 2 numbers | ranges for `[ctrlX, ctrlY]` |
| `endpointColumnByteLengths` | 4 ints ≥ 0 | column byte lengths |
| `clipBoundsFile` / `clippedSegmentCount` | string / int | both present or both absent (`hepReader.js:172`) |

**endpoints** = 4 varint columns in order `startX, startY, endX, endY`, chained in the integer domain (`decodeStrokeGeometry (hepShared.js:52)`):

```
sx = dz(col0) + prevEndX ;  sy = dz(col1) + prevEndY          // hepShared.js:88-89
ex = dz(col2) + sx       ;  ey = dz(col3) + sy                // hepShared.js:90-91
prevEndX = ex ; prevEndY = ey                                 // hepShared.js:92-93
startXf = decodeRangeUint16(sx, qMin[0], qMax[0])  … [1] sy, [2] ex, [3] ey   // hepShared.js:94-97
```

Checks: `Σ columnByteLengths === file length` (`hepShared.js:63`), every column ends exactly at its bound (`:119-122`), decoded curves `=== curveCount` (`:124`).

**meta** = `ceil(n/8)` bytes `isQuad` bitset (bit `i&7` of byte `i>>3`), then `n` × **u16 LE** style word, then the ctrl varints:

```
ch3Start = bitsetLen ; ctrlStart = bitsetLen + n*2                        // hepShared.js:73-75
styleWord = meta[ch3Start+i*2] | (meta[ch3Start+i*2+1] << 8)              // hepShared.js:116
primitiveMeta[i*4+3] = (styleWord & 0x0fff)/4095 + (styleWord >>> 12)*2   // hepShared.js:117
```

Per quad, two zigzag varints in segment order, predicted from **decoded floats**:

```
predictedX = encodeRangeUint16((startXf + endXf) * 0.5, cMin[0], cMax[0])   // hepShared.js:104
ctrlX      = decodeRangeUint16(dz + predictedX, cMin[0], cMax[0])          // hepShared.js:106
```

Non-quads set the control channel to the end point (`hepShared.js:110`). In-memory record = `[endX, endY, isQuad, packedStyle]` (`hepShared.js:113-117`).

**clip bounds** = `clippedSegmentCount * 16` B f32, consumed in ascending segment order for segments whose flags contain bit 2; both directions must match exactly (`hepShared.js:144-161`) and bounds must be finite with `min <= max` (`:152`).

### 2.6 Gradient record (only enough to classify a paint)
4 f32 per gradient in each of `gradient-meta-a … -e` (`nativeVectorGradients.js:77-91`, validated `hepReader.js:823-871`):

| section | fields |
|---|---|
| `-a` | `[kind, hasBBox, extensionFlags, background]`; kind 0 axial / 1 radial / 2 mesh; extensionFlags 0..3 |
| `-b` | `[d/det, -b/det, -c/det, a/det]` — inverse scene→gradient matrix, `det` non-zero (`hepReader.js:844-848`) |
| `-c` | `[tx, ty, x0, y0]` — translation and gradient-space start point |
| `-d` | axial `[x1, y1, 0, 0]`; radial `[x1, y1, r0, r1]`, radii ≥ 0 (`hepReader.js:855-859`) |
| `-e` | `[minX, minY, maxX, maxY]` when `hasBBox == 1`, ordered (`:867`) |

Axial gradients must have a non-degenerate axis, `D[0..1] - C[2..3]` (`:849-853`). Indices below `0` mean "no gradient" (`validateGradientRef`, `:872-876`).

## 3. Draw-run ↔ primitive correspondence
`DRAW_RUN_KINDS` order **is** the on-wire kind value (`hepSceneSections.js:28-30`):

| value | kind | one primitive = | store size (validated) |
|---|---|---|---|
| 0 | `fill` | a fill **path record** | `scene.fillPathCount` |
| 1 | `stroke` | a stroke **segment** | `scene.segmentCount` |
| 2 | `text` | a glyph instance | `scene.textInstanceCount` |
| 3 | `raster` | a raster layer | `rasterLayers.length` |
| 4 | `gradient-fill` | a gradient fill **path record** | `scene.gradientFillPathCount` |
| 5 | `gradient-stroke` | a gradient stroke **run** | `scene.gradientStrokeRunCount` |

Flags byte: bits 0-2 kind, bit 3 clip present, bit 4 optionalContent present, bit 5 `Multiply`; bits 6-7 must be zero (`if (flags & 0xc0) fail`, `hepSceneSections.js:173`). `first` is delta-coded per kind (`previousFirst[flags & 7] + cursor.readZigzagVarint()`, `:178`); `clipIndex` is delta-coded globally across all clip-carrying runs (`:182-187`). Grouped encoding (`encoding: "grouped-v1"`) reuses bit 6 = "first == previousEnd[kind]" (`decodeGroupedSceneDrawRuns`, `:245`).

For `p ∈ [run.first, run.first + run.count)`:

```
fill:            a = p*4 ; segFirst = metaA_fill[a] ; segCount = metaA_fill[a+1]
                 segments j ∈ [segFirst, segFirst+segCount) → fill-primitives-a/b at j*4
stroke:          p IS the segment index: endpoints[p*4..+3], primitiveMeta[p*4..+2],
                 stroke-styles[p*4..+3], alpha/flags primitiveMeta[p*4+3]
gradient-fill:   a = p*4 ; segFirst = gMetaA[a] ; segCount = gMetaA[a+1]
                 paint = gradient-fill-paint-meta[a..a+3] ; segments at j*4 of gradient-fill-primitives-*
gradient-stroke: r = p*4 ; segFirst = gRunA[r] ; segCount = gRunA[r+1]
                 gradientIndex = gRunA[r+2] ; maskGradientIndex = gRunA[r+3]
                 per segment j ∈ [segFirst, segFirst+segCount):
                   gradient-stroke-endpoints[j*4..+3], gradient-stroke-primitive-meta[j*4..+2],
                   gradient-stroke-styles[j*4..+3], flags gradient-stroke-primitive-meta[j*4+3]
```

Invariant (`validateVectorDrawRuns (vectorDrawOrder.js:48)`): per kind, runs sorted by `first` must start at 0 and tile the store with no gap or overlap (`if (run.first !== next) throw`, `:85`; `if (next !== count) throw`, `:89`), and `first + count <= counts[kind]` (`:65`). So `[first, first+count)` is a complete partition; the decoder may rely on it. `gradient-*` runs may not carry `Multiply` (`:72`).

Draw **order** is not in these sections: the paint graph's `draw` leaves carry a delta-coded `runIndex` (`decodeScenePaintGraph (hepSceneSections.js:444)`); group nodes carry alpha/isolated/knockout/blendMode/bounds/softMask.

## 4. A fill path record → drawable geometry
Record `p`, `a = p*4`:

| field | source | note |
|---|---|---|
| `segFirst` / `segCount` | `metaA[a]`, `metaA[a+1]` | indices **in items**, into `fill-primitives-*` |
| `bounds` | `[metaA[a+2], metaA[a+3], metaB[a], metaB[a+1]]` | clip-intersected, culling only |
| `fillRule` | `metaC[a] >= 0.5 ? EvenOdd : NonZero` | `scenePrimitives.js:346` |
| `colour` | `[metaB[a+2], metaB[a+3], metaC[a+2]]` | sRGB `[0,1]` |
| `alpha` | `metaC[a+3]` | `[0,1]`, straight (not premultiplied) |
| `hasCompanionStroke` | `metaC[a+1]` | not read by any renderer (§7 item 1) |

Reference reconstruction (`appendDenseFillPath (heprCanvas2dRenderer.js:2853)`):

```
current = None
for j in segFirst .. segFirst+segCount-1:
    (x0,y0) = (A[j*4], A[j*4+1])
    if (x0,y0) != current: move_to(x0,y0); subpath_start = (x0,y0)       # heprCanvas2dRenderer.js:2866
    (ex,ey) = (B[j*4], B[j*4+1])
    if B[j*4+2] >= 0.5: quad_to(ctrl=(A[j*4+2], A[j*4+3]), end=(ex,ey))  # :2873-2874
    else:               line_to(ex,ey)
    current = (ex,ey)
    if current == subpath_start: close(); current = None                 # :2881-2885
```

- **No verb stream, no subpath count, no close flag.** A new subpath starts wherever `start != previous end`; a contour's closing edge is an ordinary line segment (`metaA.push(segmentStart, primitiveCount, …)` counts it, `nativeContentCompiler.js:5213`).
- Only two primitives: line (`A[2..3]` duplicates the end) and quadratic (`A[2..3]` = control, end in `B[0..1]`). Winding is precomputed; the fill rule comes from the record.
- **Solid fills carry no gradient field.** A record is a gradient fill iff it lives in `gradient-fill-*` (kind 4); paint = `gradient-fill-paint-meta[a] = [gradientIndex, maskGradientIndex, paintOrder, pageIndex]` (`nativeVectorGradients.js:112`), alpha = `gradient-fill-path-meta-c[a+3]`. `gradientIndex >= 0` selects `gradient-meta-a…e` + LUT row `gradientIndex`; `maskGradientIndex >= 0` is a luminosity mask, `-1` = none (`scenePrimitives.js:362-363`).
- Gradient geometry is a closed 4-segment quad (`gradientFillPathMetaA.set([index*4, 4, minX, minY])`, `nativeVectorGradients.js:109`; segments `:113-120`), so `segCount == 4` there — read the field anyway.

## 5. Stroke records
Each segment is an independent line or quadratic with its own pen; there is no polyline, join, or dash record.

| piece | where | layout |
|---|---|---|
| start point | `endpoints[i*4+0..1]` | f32 from the csq16 columns |
| control point | `endpoints[i*4+2..3]` | f32, equals the end point when `isQuad == 0` |
| end point | `primitiveMeta[i*4+0..1]` | f32 |
| `isQuad` | `primitiveMeta[i*4+2]` | 0/1 |
| alpha + flags | `primitiveMeta[i*4+3]` | f32 `alpha + flags*2` |
| half width, colour | `stroke-styles[i*4+0..3]` | f32 |
| clip rect | `stroke-clip-bounds` (sparse) | f32 vec4, only when `flags & 4` |

Unpack the file-side style word exactly: `flags = word >>> 12` (4 bits), `alpha = (word & 0x0FFF) / 4095` — **not /4096** (`hepShared.js:117`).

Flags: bit 0 hairline (`DENSE_PDF_STROKE_STYLE_FLAG_HAIRLINE`, `nativeContentCompiler.js:174`), bit 1 round cap (`STROKE_STYLE_FLAG_ROUND_CAP`, `:175`), bit 2 clipped (`STROKE_STYLE_FLAG_CLIPPED = 1 << 2`, `hepShared.js:168`). The in-memory mirror is `alpha + flags*2`, unpacked as `styleFlags(v) = floor(v/2 + 1e-6)` and `styleAlpha(v) = clamp01(v - styleFlags*2)` (`scenePrimitives.js:191-192`).

**Cap/join/miter/dash are not stored.** Square caps and non-default joins are rejected — `assertSupportedStrokeState` throws "not representable by the stroke store" (`nativeContentCompiler.js:2877-2882`) — and dashes are baked into segment geometry before writing: `emitSegmentsFromPath(…, this.state.lineDash, this.state.dashPhase, …)` (`:2589`). Cap is round or butt only; join is miter/limit-10 only.

Gradient strokes: a run `[segFirst, segCount, gradientIndex, maskGradientIndex]` + `[paintOrder, pageIndex, 0, 0]` covers `segCount` consecutive segments; geometry in `gradient-stroke-endpoints` (same in-memory layout), alpha/flags in `gradient-stroke-primitive-meta[i*4+3]`, width in `gradient-stroke-styles[i*4]`, colour from the gradient (`scenePrimitives.js:338-339`).

## 6. Traps
1. **Two kind orders exist.** Runs use `["fill","stroke","text","raster","gradient-fill","gradient-stroke"]` (`hepSceneSections.js:29`); `pagePrimitiveRanges` uses `["stroke","fill","text","raster","gradient-fill","gradient-stroke"]` (`scenePageViews.js:7`), stride 12 per page. Do not share one enum.
2. **A `fill` run counts path records, not segments**: `first: Math.round(scene.fillPathMetaA[i]), count: Math.round(scene.fillPathMetaA[i + 1])` (`scenePrimitives.js:231-232`). The segment range is one level deeper.
3. **`metaA[a+1]` is a segment count including closing edges**, not a subpath count: `metaA.push(segmentStart, primitiveCount, …)` (`nativeContentCompiler.js:5213`).
4. **`A[2..3]` is not always an end point.** Line: `segmentsA.push(x0, y0, x1, y1)` duplicates the end (`nativeContentCompiler.js:5115`); quad: `segmentsA.push(x0, y0, cx, cy)` is the control (`:5126`). Decide by `B[2]`.
5. **`B[2]` is a quantized float**, so test `if (paths.fillSegmentsB[offset + 2] >= 0.5)` (`heprCanvas2dRenderer.js:2873`) — never `== 1`.
6. **Stroke style is half-width + RGB only**: `color = [styles[first+1], styles[first+2], styles[first+3]]` (`scenePrimitives.js:329`), `strokeWidth: 2 * scene.styles[i]` (`:372`). Alpha is in `primitiveMeta[i*4+3]`, not here.
7. **Alpha divisor is 4095**: `(styleWord & 0x0fff) / 4095` (`hepShared.js:117`), packed `Math.round(alpha * 4095)` (`:574`).
8. **The f32 style field is `alpha + flags*2`**, unpacked with `floor(value / 2 + 1e-6)` (`scenePrimitives.js:191`). Treating `primitiveMeta[..+3]` as plain alpha loses the flags.
9. **`.q16dc` delta chains are u16 and must wrap**: `dstQuantized[i * stride + channel] = prev` into a `Uint16Array` (`parsedDataVarint.js:277`). An unchecked `i32` accumulator diverges whenever a chain crosses 0.
10. **Fill item counts are never compared with the scene counts.** Only `gradient-*` entries assert `entry.logicalItemCount !== expectedCount` (`hepReader.js:471`); fills and `stroke-styles` are merely trimmed (`hepReader.js:478-482`), which throws only when short (`:915`). `scene.fillPathCount` itself defaults to the texture count (`hepReader.js:435`).
11. **`componentType` beats the suffix.** `fill-primitives-*` are `.q16dc` today (`hepShared.js:459`) but `float32` is legal for the same names; the reader branches on `componentType` (`hepShared.js:588`), not on the extension.
12. **`layout: "interleaved"` is a lie for `.q16dc`**: `packTextureForZip` returns `layout: "interleaved"` (`hepShared.js:483`) although the bytes are four concatenated columns; `componentType` short-circuits the layout check (`:588`).
13. **`.f32cm` is legal for every f32 section here** (path meta, styles): `item i, channel c` at `(c*itemCount + i)*4` (`parsedDataEncoding.js:73`), payload length multiple of 16 (`:96`).
14. **Stroke endpoints are not chainable across segments.** Start of segment *i+1* uses `qMin[0..1]`, end of segment *i* uses `qMin[2..3]` (`hepShared.js:94-97`) — two independent ranges, so equality can fail by one LSB. Use each segment's own start/end.
15. **The control predictor runs on decoded floats in f64**: `(startXFloat + endXFloat) * 0.5` then `encodeRangeUint16` (`hepShared.js:104-105`). Doing the midpoint in f32, or using pre-quantization values, changes the result.
16. **`manifest.strokeGeometry` is not a texture**: its own three entries (`hepWriter.js:106-113`), and `segmentCount` comes from that descriptor, not from `stroke-styles.logicalItemCount` (`hepReader.js:437`).
17. **`geometry/stroke-clip-bounds.f32` is sparse and positional**: only segments with flag bit 2, ascending, and the loader demands `clipIndex === clippedSegmentCount` at the end (`hepShared.js:159-161`). Indexing by segment number mis-assigns every clipped stroke after the first unclipped one.
18. **Fill bounds are clip-intersected** (`visibleBounds = clipBounds ? intersectBounds(...) : localBounds`, `nativeContentCompiler.js:5201`) — usable for culling, not as path extents.
19. **Solid fill/stroke records carry no page index**; only `gradient-fill` (`paintMeta[+3]`) and `gradient-stroke` (`runMetaB[+1]`) do. Solid primitives are attributed by bounds vs `pageRects` (`scenePageViews.js:72-84`) unless `scene.pagePrimitiveRanges` exists.
20. **The only section eligible for container codec 2 (vec4 palette) is `textures/stroke-styles.f32` / `.f32cm`**: `isPaletteCandidate` (`hepContainerWriter.js:171`), applied at `:91`. Payload: `u16 count`, `u16 reserved == 0`, `count × 16` B LE f32 vec4, then `itemCount` u8 indices, `itemCount = decodedLength/16` (`decodeFloat32Palette (hepContainerPalette.js:8)`). If the container layer already expands codec 2 this is moot; stroke-styles is where it will first appear.
21. **`width` / `height` / `channels` / `byteLength` / `paddedFloatCount` in `manifest.textures[]` are decoration.** The loader reads `name`, `file`, `componentType`, `layout`, `byteShuffle`, `predictor`, `quantizationMin/Max`, `columnByteLengths`, `logicalItemCount`, `logicalFloatCount` (`hepReader.js:377`, `hepShared.js:583`). Sizing from `width*height` misreads every `.q16dc`.
22. **`Multiply` is legal only on solid runs**: `if (run.blendMode && run.kind.startsWith("gradient-")) throw` (`vectorDrawOrder.js:72`).

## 7. Unknowns
1. **`fill-path-meta-c[1]` (`hasCompanionStroke`)** — written as `hasCompanionStroke ? 1 : 0` (`nativeContentCompiler.js:5215`), copied on merges (`pdfVectorExtractor.js:820`), read by no renderer. Its meaning beyond "the writer had a companion stroke" is not settled here.
2. **`paddedFloatCount`** is written equal to `logicalFloatCount` (`hepWriter.js:262`) and never read.
3. **`textureLayout` is a build option** (`buildHepBlobForLayout(scene, sceneStats, label, textureLayout, …)`); both forms are legal for the same section, and the default when `layout` is absent is `"interleaved"` (`hepShared.js:594`). Read it per file.
4. **Radial radius order**: `gradient-meta-d = [x1, y1, r0, r1]`; the loader only proves `D[2] >= 0 && D[3] >= 0` (`hepReader.js:855-859`), so which is the start circle is not settled by the scene files.
5. **`gradient-stroke` production**: the loader supports the run records (`hepReader.js:893-908`) but the analytic compiler emits `gradientStrokeRunCount: 0` (`nativeVectorGradients.js:129`). Whether a v9 export can carry non-zero runs is unproven — treat those sections as optional.
6. **`scene.pathCount`, `sourceSegmentCount`, `mergedSegmentCount`, `discarded*Count`, `imagePaintOpCount`** appear to be statistics; no fill/stroke decode path reads them.
7. **The loader does not range-check solid fill segments** — nothing asserts `metaA[a] + metaA[a+1] <= fillSegmentCount` (contrast the gradient path, `hepReader.js:879-884`). This is a loader gap, not a format guarantee: a Rust decoder must bound-check itself.
