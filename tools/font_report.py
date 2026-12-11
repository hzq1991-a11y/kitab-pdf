import sys
import fitz

path = sys.argv[1]
doc = fitz.open(path)
out = []
for pno in [1, 2, 4, 9]:
    if pno >= doc.page_count:
        continue
    page = doc[pno]
    imgs = page.get_images(full=True)
    fonts = page.get_fonts(full=True)
    words = page.get_text("words")
    out.append(f"--- page {pno + 1} imgs={len(imgs)} words={len(words)} fonts={len(fonts)}")
    for f in fonts[:8]:
        xref, ext, ftype, basefont, name, enc = f[0], f[1], f[2], f[3], f[4], f[5]
        out.append(f"    font xref={xref} ext={ext} type={ftype} base={basefont!r} enc={enc}")
    for w in words[:4]:
        x0, y0, x1, y1 = w[:4]
        out.append(f"    word {w[4][:12]!r} ({x0:.1f},{y0:.1f})-({x1:.1f},{y1:.1f})")
with open("fonts_report.txt", "w", encoding="utf-8") as fh:
    fh.write("\n".join(out))
print("\n".join(out[:40]))
