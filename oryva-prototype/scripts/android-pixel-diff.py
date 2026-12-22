"""Compare two Android screenshots at native resolution (Pillow).

Use the same phone, orientation, display scale, locale and app state. Keep
captures outside the checkout. Only aggregate pixel counts go to stdout.
"""
import argparse

from PIL import Image, ImageChops, ImageStat


def compare(reference, candidate, box, threshold):
    a = reference.crop(box).convert("RGB")
    b = candidate.crop(box).convert("RGB")
    delta = ImageChops.difference(a, b)
    r, g, b = delta.split()
    histogram = ImageChops.lighter(r, ImageChops.lighter(g, b)).histogram()
    pixels = sum(histogram)
    changed = sum(histogram[threshold + 1:])
    print(f"{box}: exact={histogram[0]}/{pixels} "
          f"max_channel_delta>{threshold}={changed} ({changed / pixels:.3%}) "
          f"mean_absolute_rgb_error={sum(ImageStat.Stat(delta).mean) / 3:.3f}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference")
    parser.add_argument("candidate")
    parser.add_argument("--box", type=int, nargs=4, action="append",
                        metavar=("LEFT", "TOP", "RIGHT", "BOTTOM"),
                        help="physical pixels; right and bottom exclusive; repeatable")
    parser.add_argument("--threshold", type=int, default=10)
    args = parser.parse_args()
    if not 0 <= args.threshold <= 255:
        parser.error("threshold must be in [0, 255]")
    with Image.open(args.reference) as a, Image.open(args.candidate) as b:
        if a.size != b.size:
            parser.error(f"screen sizes differ: {a.size} vs {b.size}")
        for box in args.box or [(0, 0, *a.size)]:
            left, top, right, bottom = box
            if not (0 <= left < right <= a.width and 0 <= top < bottom <= a.height):
                parser.error(f"invalid region {box} for {a.size}")
            compare(a, b, tuple(box), args.threshold)


if __name__ == "__main__":
    main()
