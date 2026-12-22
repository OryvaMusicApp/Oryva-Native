"""Check a settled Play or Pause icon in a saved, unscaled player frame.

The default crop is the Home mini-player on SM-A175F at 421 dpi. Use --box
for fullscreen or other sizes. For the desktop mini-player use --dark and
crop inside its white button. Works offline without device input.
"""
import argparse

from PIL import Image, ImageChops, ImageStat


def verify_backdrop(frame, y):
    """Detect a horizontal break in the gradient at a system bar boundary."""
    if not 0 < y < frame.height:
        raise ValueError("System bar boundary outside frame")
    above = frame.crop((0, y - 1, frame.width, y)).convert("RGB")
    below = frame.crop((0, y, frame.width, y + 1)).convert("RGB")
    jump = sum(ImageStat.Stat(ImageChops.difference(above, below)).mean) / 3
    print(f"Backdrop at y={y}: mean channel difference {jump:.2f}")
    if jump > 5:
        raise ValueError("Discontinuous player background")


def verify(image, state, dark=False):
    # Keep only pixels bright in all channels to exclude colored backgrounds.
    r, g, b = image.convert("RGB").split()
    if dark:
        r, g, b = (ImageChops.invert(channel) for channel in (r, g, b))
    ink = ImageChops.darker(ImageChops.darker(r, g), b)
    bounds = ink.point(lambda c: 255 if c >= 190 else 0).getbbox()
    if not bounds or min(bounds) == 0 or bounds[2] == ink.width or bounds[3] == ink.height:
        raise ValueError("Missing or clipped icon; check the crop")
    icon = ink.crop(bounds)
    w, h = icon.size
    if min(w, h) < 10 or not 0.8 <= w / h <= 1.1:
        raise ValueError(f"Unexpected icon size {w}x{h}")
    if state == "play":
        # Inspect the shared edge of the old split path, clear of the outline.
        center = icon.crop((w // 4, h * 2 // 5, (w * 3 + 4) // 5, h * 3 // 5))
        low, high = center.getextrema()
        if low < 225 or high - low > 4:
            raise ValueError(f"Play interior brightness varies: {low}..{high}")
        if icon.getpixel((w * 3 // 4, h // 8)) >= 190:
            raise ValueError("Expected a triangle")
        print(f"Play {w}x{h}, interior {low}..{high}")
    else:
        # Compare corresponding sides at their actual rasterized positions.
        bars = []
        for half in (icon.crop((0, 0, w // 2, h)), icon.crop((w // 2, 0, w, h))):
            box = half.point(lambda c: 255 if c >= 190 else 0).getbbox()
            if not box or box[1] > 1 or box[3] < h - 1 or box[2] - box[0] > w * 0.45:
                raise ValueError("Expected two separated vertical bars")
            bars.append(half.crop(box))
        a, b = bars
        if abs(a.width - b.width) > 1 or abs(a.height - b.height) > 1:
            raise ValueError(f"Pause bars differ in size: {a.size}, {b.size}")
        # A clipped corner can leave the same bounding box but different area.
        for y in (0, h - 1):
            widths = [sum(bar.getpixel((x, min(y, bar.height - 1))) >= 170
                          for x in range(bar.width)) for bar in bars]
            if abs(widths[0] - widths[1]) > 2:
                raise ValueError(f"Different corner widths: {widths}")
        print(f"Pause {w}x{h}, bars {a.size}, {b.size}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("state", choices=("play", "pause"))
    parser.add_argument("frame")
    parser.add_argument("--dark", action="store_true")
    parser.add_argument("--status-bottom", type=int, help="first physical row below the status bar")
    parser.add_argument("--gesture-top", type=int, help="first physical row of the gesture bar")
    parser.add_argument("--box", nargs=4, type=int, default=(835, 2008, 934, 2109))
    args = parser.parse_args()
    with Image.open(args.frame) as frame:
        verify(frame.crop(tuple(args.box)), args.state, args.dark)
        for boundary in (args.status_bottom, args.gesture_top):
            if boundary is not None:
                verify_backdrop(frame, boundary)
