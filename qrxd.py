#!/usr/bin/env python3
from __future__ import annotations

import argparse
import sys

try:
    import tkinter as tk
except Exception as e:
    sys.stderr.write("tkinter (X11) is required to run qrxd: %s\n" % e)
    raise SystemExit(2)

try:
    from PIL import Image, ImageTk
    import qrcode
except ImportError as e:
    sys.stderr.write("Missing dependency (%s). Install with:\n    pip install qrcode pillow\n" % e)
    raise SystemExit(2)

import qrxproto


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="qrxd",
        description="Encode a file as an ordered sequence of QR codes shown on screen.")
    p.add_argument("file", help="path to the file whose contents will be transmitted")
    p.add_argument("--qr-time", type=int, default=2000, metavar="MS", help="milliseconds each QR code is displayed (default: 2000)")
    p.add_argument("--box-size", type=int, default=None, metavar="PX", help="module size in pixels for the generated QRs (auto if omitted)")
    p.add_argument("--border", type=int, default=4, metavar="N", help="QR quiet-zone border in modules (default: 4)")
    p.add_argument("--save-png", action="store_true", help="also save every frame as <file>.frame-NNNN.png")
    return p


def make_qr_image(payload: str, box_size: int | None, border: int) -> Image.Image:
    qr = qrcode.QRCode(
        error_correction=qrcode.constants.ERROR_CORRECT_M,
        box_size=box_size if box_size else 8,
        border=border,
    )
    qr.add_data(payload)
    qr.make(fit=True)
    return qr.make_image(fill_color="black", back_color="white").convert("RGB")


def auto_box_size(frames: list[str], target_px: int = 720) -> int:
    best = 8
    for fs in frames:
        qr = qrcode.QRCode(error_correction=qrcode.constants.ERROR_CORRECT_M)
        qr.add_data(fs)
        qr.make(fit=True)
        mods = qr.modules_count + 8
        best = min(best, target_px // max(1, mods))
    return max(2, best)


class App:
    def __init__(self, root: tk.Tk, frames: list[str], name: str, qr_time_ms: int, box_size: int | None = None, border: int = 4):
        self.root = root
        self.frames = frames
        self.name = name
        self.qr_time_ms = max(50, qr_time_ms)
        self.index = 0
        self.paused = False
        self._timer = None

        root.title("qrxd - %s" % name)
        root.configure(bg="white")

        self.canvas = tk.Canvas(root, bg="white", highlightthickness=0)
        self.canvas.pack(fill=tk.BOTH, expand=True)
        self.status_var = tk.StringVar()
        status = tk.Label(root, textvariable=self.status_var, anchor="w", font=("TkDefaultFont", 12), padx=8, pady=4, bg="#eee")
        status.pack(side=tk.BOTTOM, fill=tk.X)

        root.bind("<space>", self.toggle_pause)
        root.bind("<Right>", self.advance_manual)
        root.bind("<Left>", self.reverse_manual)
        root.bind("q", lambda e: root.destroy())
        root.protocol("WM_DELETE_WINDOW", root.destroy)
        self.canvas.bind("<Configure>", lambda e: self.render_current())

        box = auto_box_size(frames) if box_size is None else box_size
        self.pil_images: list[Image.Image] = []
        self.images: list[ImageTk.PhotoImage] = []
        for f in frames:
            img = make_qr_image(f, box, border=border)
            self.pil_images.append(img)
            self.images.append(ImageTk.PhotoImage(img))

        self.render_current()

    def _scaled(self, index: int):
        img = self.pil_images[index]
        w, h = img.size
        cw = max(1, self.canvas.winfo_width())
        ch = max(1, self.canvas.winfo_height())
        scale = min(1.0, (cw - 8) / w, (ch - 8) / h) if (w and h) else 1.0
        if scale >= 1.0:
            return self.images[index]
        new_w, new_h = max(2, int(w * scale)), max(2, int(h * scale))
        resized = img.resize((new_w, new_h), Image.NEAREST)
        return ImageTk.PhotoImage(resized)

    def render_current(self):
        if not (0 <= self.index < len(self.frames)):
            return
        img = self._scaled(self.index)
        kind = "header" if self.index == 0 else "chunk %d/%d" % (self.index, max(1, len(self.frames) - 1))
        cw, ch = max(1, self.canvas.winfo_width()), max(1, self.canvas.winfo_height())
        self.canvas.delete("all")
        self.canvas.create_image(cw // 2, ch // 2, image=img, anchor="center", tags="qr")
        self.status_var.set(
            "%s | frame %d/%d (%s) | every %d ms | space=pause q=quit"
            % (self.name, self.index + 1, len(self.frames), kind, self.qr_time_ms)
        )

    def _arm_timer(self):
        if not self.paused:
            self._timer = self.root.after(self.qr_time_ms, self.advance)

    def advance(self):
        self.index += 1
        if self.index >= len(self.frames):
            self.status_var.set("%s | done -- looping from start (q to quit)" % self.name)
            self._timer = self.root.after(self.qr_time_ms * 2, self.reset)
        else:
            self.render_current()
            self._arm_timer()

    def advance_manual(self, _event=None):
        self.index += 1
        if self.index >= len(self.frames):
            self.index = 0
        self.render_current()

    def reverse_manual(self, _event=None):
        self.index -= 1
        if self.index < 0:
            self.index = len(self.frames) - 1
        self.render_current()

    def reset(self):
        self.index = 0
        self.render_current()
        self._arm_timer()

    def toggle_pause(self, _event=None):
        self.paused = not self.paused
        if self.paused:
            if self._timer is not None:
                self.root.after_cancel(self._timer)
                self._timer = None
            self.status_var.set("PAUSED -- press space to resume")
        else:
            self.render_current()
            self._arm_timer()


def save_frames_png(frames: list[str], path: str, box_size: int | None, border: int) -> str:
    import os
    d = os.path.dirname(os.path.abspath(path)) or "."
    base, _ext = os.path.splitext(os.path.basename(path))
    outdir = os.path.join(d, base + "_qr")
    os.makedirs(outdir, exist_ok=True)
    box = auto_box_size(frames) if box_size is None else box_size
    for i, f in enumerate(frames):
        make_qr_image(f, box, border=border).save(
            os.path.join(outdir, "frame-%04d.png" % i))
    return outdir


def main(argv=None):
    args = build_arg_parser().parse_args(argv)

    try:
        with open(args.file, "rb") as fh:
            data = fh.read()
    except OSError as e:
        sys.stderr.write("qrxd: cannot read %s: %s\n" % (args.file, e))
        return 1

    frames = qrxproto.qr_strings_for_file(data, args.file)
    qr_time_ms = max(50, args.qr_time)
    print("qrxd: %s -> %d QR frame(s), %d ms each" % (args.file, len(frames), qr_time_ms))

    if args.save_png:
        outdir = save_frames_png(frames, args.file, args.box_size, args.border)
        print("saved %d frame PNGs to %s/" % (len(frames), outdir))

    root = tk.Tk()
    App(root, frames, args.file, qr_time_ms,
        box_size=args.box_size, border=args.border)
    root.mainloop()
    return 0


if __name__ == "__main__":
    sys.exit(main())
