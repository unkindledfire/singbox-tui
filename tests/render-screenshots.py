"""Render the synthetic Ratatui frames exported by the screenshots test."""
import json
import os
from pathlib import Path
from PIL import Image, ImageDraw, ImageFont

root = Path(__file__).resolve().parents[1]
fonts = Path(os.environ.get("BOXTUI_FONTS", "/usr/share/fonts/truetype"))
normal, bold, wide = (
    ImageFont.truetype(str(fonts / path), 20)
    for path in ("dejavu/DejaVuSansMono.ttf", "dejavu/DejaVuSansMono-Bold.ttf", "wqy/wqy-zenhei.ttc")
)
background = "#101722"
palette = {
    "Cyan": "#66d9e8", "Green": "#70dfaa", "Yellow": "#ffce77",
    "Red": "#ff868e", "Gray": "#bed0df", "DarkGray": "#8597ae",
    "Black": "#0e1521", "White": "#ffffff", "Blue": "#82aaff",
    "Magenta": "#d0a2ff", "LightCyan": "#90edff",
}
for name in ("dashboard", "proxies", "quick-import", "diagnostics"):
    source = root / "target" / "ux" / "screens" / (name + ".json")
    cols, rows, cells = json.loads(source.read_text(encoding="utf-8"))
    image = Image.new("RGB", (cols * 12 + 48, rows * 24 + 48), background)
    draw = ImageDraw.Draw(image)
    for x, y, size, symbol, fg, bg, strong in cells:
        x, y = x * 12 + 24, y * 24 + 24
        if bg != "Reset":
            draw.rectangle((x, y, x + size * 12 - 1, y + 23), fill=palette.get(bg, bg))
        font = wide if size > 1 else bold if strong else normal
        color = "#e6edf6" if fg == "Reset" else palette.get(fg, fg)
        draw.text((x + 6 * size, y + 12), symbol, font=font, fill=color, anchor="mm")
    image.save(root / "assets" / (name + ".png"), optimize=True)
