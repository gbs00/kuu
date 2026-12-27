# Kuu · 留白

Kuu 取名自「空」。最初的设想是把散落各处的文章收在一起，让读者像读纸书一样安静地读，随手留下几句高亮和眉批。

这一版保留了原图标右上方的缺口。墨圈中间是一块完整的空白，开口处只放一枚琥珀色书签，像是读到一句想再回来看看的话。暖米纸、墨色和琥珀色取自[阅读器主题](../../apps/desktop/src/styles/theme.css)。

![从左到右为 256、128、64、32 和 16 像素，在浅色和深色背景下的实际显示效果](preview.png)

- [Kuu.png](Kuu.png) 为 1024 × 1024 的透明底图标，按 macOS 图标网格居中。
- [Kuu.icns](Kuu.icns) 含 16、32、128、256、512 点各自的 1× 和 2× 资源。已用 iconutil 解包检查。16 像素下书签呈一小段金色。
- [Kuu-source.png](Kuu-source.png) 为内置 imagegen 生成的 1254 × 1254 原图。

## 生成提示词

```text
Use case: logo-brand
Asset type: one finished, production-ready macOS Dock application icon for Kuu, a quiet personal reading desk. Square canvas, transparent exterior.
Design: A single tactile square of warm ivory paper with generous macOS continuous rounded corners, seen perfectly straight-on. On its face, a very bold, beautiful Japanese sumi ink ensō, interrupted only at the upper right. A slim, rich honey-amber bookmark ribbon descends straight from the top edge of the tile at 72% across. Its precisely cut inverted-V fishtail nestles in the open space between the two ink ends at 1:30, with clear ivory breathing space around the tip. This placement is the visual idea: the bookmark is the missing piece of the circle. The ribbon is short, about 11% of tile width and 32% of tile height. It wraps flush over the top edge and casts the tiniest contact shadow on paper. No part of it sticks out. One solid amber bookmark only.
The sole black mark is a master calligrapher's ONE powerful, nearly circular brushstroke, visually centered, 74% the width of the tile. Weight varies from broad and ink-rich in the lower and left arc to a graceful dry-brush lift near the top right. A few controlled fine tracks from the brush hairs along the stroke, slightly uneven edges, dense, velvety almost-black ink #2a2622. Bold legible silhouette, not a mechanical ring. A luminous, totally empty large round center of untouched paper. The open interval from about 12:45 to 2:20 stays legible even at tiny sizes. No other ink anywhere.
Materials: warm off-white #f7f3eb fine uncoated book paper with the faintest real paper grain, softly burnished rounded edge with an extremely shallow bevel, subtle light from upper left, thread-fine weave of the golden ochre ribbon, near-flat relief. Sophisticated, quietly luxurious, confident reduction. Restrained warm cream, ink charcoal and that single saturated amber #EBA52F accent. 
Framing: one perfectly square upright tile, front elevation, no perspective, equal margins. Centered on fully TRANSPARENT canvas with about 9% transparent padding on each side, all four corners fully visible. The tile itself is solid opaque ivory, including the center of the circle. Tiny, soft neutral contact shadow close under the tile only. Deliver just the isolated icon.
Avoid all text, lettering, kanji, stamps or seals, ink splashes, red, extra marks, extra rings, lines, borders, book spines, page stacks, exaggerated 3D, plastic gloss, backgrounds, mockups and watermarks.
```
