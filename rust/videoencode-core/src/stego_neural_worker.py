"""Embedded standalone PyTorch worker for Tier 2 neural steganography (VS256).

Spawned by Rust/Python host code with raw limited-range BT.709 yuv420p chunks.
Never uses PIL.Image.convert('YCbCr') and never uses float64 on MPS.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

import numpy as np
import torch
import torch.nn.functional as F


def _pick_device() -> torch.device:
    if getattr(torch.backends, "mps", None) and torch.backends.mps.is_available():
        return torch.device("mps")
    if torch.cuda.is_available():
        return torch.device("cuda")
    return torch.device("cpu")


def _yuv420p_to_rgb_bt709(y_u8: np.ndarray, cb_u8: np.ndarray, cr_u8: np.ndarray, device: torch.device) -> torch.Tensor:
    """Convert limited-range BT.709 yuv420p [H,W]/[H/2,W/2] -> float32 RGB [1,3,H,W] in [0,1]."""
    h, w = y_u8.shape
    y = torch.from_numpy(y_u8).to(device=device, dtype=torch.float32)
    cb = torch.from_numpy(cb_u8).to(device=device, dtype=torch.float32).unsqueeze(0).unsqueeze(0)
    cr = torch.from_numpy(cr_u8).to(device=device, dtype=torch.float32).unsqueeze(0).unsqueeze(0)
    cb_up = F.interpolate(cb, size=(h, w), mode="bilinear", align_corners=False).squeeze(0).squeeze(0)
    cr_up = F.interpolate(cr, size=(h, w), mode="bilinear", align_corners=False).squeeze(0).squeeze(0)
    yp = (y - 16.0) / 219.0
    cbp = (cb_up - 128.0) / 224.0
    crp = (cr_up - 128.0) / 224.0
    r = yp + 1.5748 * crp
    g = yp - 0.1873 * cbp - 0.4681 * crp
    b = yp + 1.8556 * cbp
    return torch.stack([r, g, b], dim=0).unsqueeze(0).clamp(0.0, 1.0)


def _rgb_to_yuv420p_bt709(rgb: torch.Tensor) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Convert float32 RGB [1,3,H,W] in [0,1] -> limited-range BT.709 yuv420p uint8 planes."""
    r = rgb[0, 0]
    g = rgb[0, 1]
    b = rgb[0, 2]
    y = 0.2126 * r + 0.7152 * g + 0.0722 * b
    cb = -0.114572 * r - 0.385428 * g + 0.5 * b
    cr = 0.5 * r - 0.454153 * g - 0.045847 * b
    cb_ds = F.interpolate(cb.unsqueeze(0).unsqueeze(0), scale_factor=0.5, mode="bilinear", align_corners=False).squeeze(0).squeeze(0)
    cr_ds = F.interpolate(cr.unsqueeze(0).unsqueeze(0), scale_factor=0.5, mode="bilinear", align_corners=False).squeeze(0).squeeze(0)
    y_u8 = (y * 219.0 + 16.0).round().clamp(16.0, 235.0).to(torch.uint8).cpu().numpy()
    cb_u8 = (cb_ds * 224.0 + 128.0).round().clamp(16.0, 240.0).to(torch.uint8).cpu().numpy()
    cr_u8 = (cr_ds * 224.0 + 128.0).round().clamp(16.0, 240.0).to(torch.uint8).cpu().numpy()
    return y_u8, cb_u8, cr_u8


def _bytes_to_msg_tensor(seg_bytes: bytes, device: torch.device) -> torch.Tensor:
    bits = []
    for byte in seg_bytes[:32]:
        for shift in range(7, -1, -1):
            bits.append(float((byte >> shift) & 1))
    return torch.tensor([bits], dtype=torch.float32, device=device)


def _bits_to_bytes(bits: list[int]) -> bytes:
    out = bytearray(32)
    for i, bit in enumerate(bits[:256]):
        if bit:
            out[i >> 3] |= 1 << (7 - (i & 7))
    return bytes(out)


def _load_model(model_path: str, model_id: str, device: torch.device):
    if model_id == "videoseal-1.0" or model_path.endswith(".jit"):
        model = torch.jit.load(model_path, map_location="cpu").to(device)
        model.eval()
        return model
    if model_id == "pixelseal":
        try:
            import videoseal  # type: ignore
        except ImportError as exc:
            raise RuntimeError(
                "PixelSeal requires the 'videoseal' Python package in the managed venv "
                "(VideoSeal v1.0 works with torch+torchvision+numpy alone)."
            ) from exc
        model = videoseal.load(model_path)
        model = model.to(device)
        model.eval()
        return model
    raise RuntimeError(f"Unsupported neural model id: {model_id}")


def _emit_progress(phase: str, percent: float, message: str) -> None:
    ev = {"phase": phase, "percent": round(percent, 1), "message": message}
    sys.stderr.write(f"PROGRESS:{json.dumps(ev)}\n")
    sys.stderr.flush()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", choices=("embed", "detect"), required=True)
    parser.add_argument("--model-id", required=True)
    parser.add_argument("--model-path", required=True)
    parser.add_argument("--input-yuv", required=True)
    parser.add_argument("--output-yuv")
    parser.add_argument("--width", type=int, required=True)
    parser.add_argument("--height", type=int, required=True)
    parser.add_argument("--frames", type=int, required=True)
    parser.add_argument("--seg-frames", type=int, default=12)
    parser.add_argument("--step-size", type=int, default=2)
    parser.add_argument("--scaling-w", type=float, default=0.20)
    parser.add_argument("--segments-hex", default="")
    args = parser.parse_args()

    device = _pick_device()
    model = _load_model(args.model_path, args.model_id, device)
    w, h = args.width, args.height
    cw, ch = w // 2, h // 2
    y_sz = w * h
    uv_sz = cw * ch
    frame_sz = y_sz + uv_sz * 2

    if args.mode == "embed":
        assert args.output_yuv is not None
        segs = [bytes.fromhex(x) for x in args.segments_hex.split(",") if x]
        if not segs:
            raise RuntimeError("No VS256 segments supplied to worker")
        last_delta: torch.Tensor | None = None
        last_seg = -1
        with open(args.input_yuv, "rb") as fin, open(args.output_yuv, "wb") as fout, torch.no_grad():
            for fi in range(args.frames):
                raw = fin.read(frame_sz)
                if len(raw) < frame_sz:
                    break
                y = np.frombuffer(raw, dtype=np.uint8, count=y_sz).reshape((h, w))
                cb = np.frombuffer(raw, dtype=np.uint8, count=uv_sz, offset=y_sz).reshape((ch, cw))
                cr = np.frombuffer(raw, dtype=np.uint8, count=uv_sz, offset=y_sz + uv_sz).reshape((ch, cw))
                seg_idx = (fi // max(1, args.seg_frames)) % len(segs)
                img_o = _yuv420p_to_rgb_bt709(y, cb, cr, device)
                if last_delta is None or seg_idx != last_seg or (fi % max(1, args.step_size) == 0):
                    msg = _bytes_to_msg_tensor(segs[seg_idx], device)
                    img_w = model.embed(img_o, msg).to(dtype=torch.float32)
                    last_delta = img_w - img_o
                    last_seg = seg_idx
                img_out = (img_o + float(args.scaling_w) * last_delta).clamp(0.0, 1.0)
                yo, cbo, cro = _rgb_to_yuv420p_bt709(img_out)
                fout.write(yo.tobytes())
                fout.write(cbo.tobytes())
                fout.write(cro.tobytes())
                if (fi + 1) % 4 == 0 or fi + 1 == args.frames:
                    _emit_progress("embedding", (fi + 1) * 100.0 / max(1, args.frames), f"Neural frame {fi + 1}/{args.frames}")
        print(json.dumps({"ok": True, "device": str(device), "frames": args.frames}))
        return 0

    # detect mode with explicit l2norm_avg pooling over seg_frames windows
    windows: list[list[np.ndarray]] = []
    logits_all: list[np.ndarray] = []
    with open(args.input_yuv, "rb") as fin, torch.no_grad():
        for fi in range(args.frames):
            raw = fin.read(frame_sz)
            if len(raw) < frame_sz:
                break
            y = np.frombuffer(raw, dtype=np.uint8, count=y_sz).reshape((h, w))
            cb = np.frombuffer(raw, dtype=np.uint8, count=uv_sz, offset=y_sz).reshape((ch, cw))
            cr = np.frombuffer(raw, dtype=np.uint8, count=uv_sz, offset=y_sz + uv_sz).reshape((ch, cw))
            img_w = _yuv420p_to_rgb_bt709(y, cb, cr, device)
            z = model.detect(img_w).to(dtype=torch.float32).reshape(-1)
            z_norm = z / torch.clamp(torch.linalg.norm(z), min=1e-8)
            logits_all.append(z_norm.cpu().numpy())
            if (fi + 1) % 4 == 0 or fi + 1 == args.frames:
                _emit_progress("decoding", (fi + 1) * 100.0 / max(1, args.frames), f"Neural detect {fi + 1}/{args.frames}")

    seg_len = max(1, args.seg_frames)
    stride = max(1, seg_len // 2)
    candidates_hex: list[str] = []
    for start in range(0, max(1, len(logits_all) - seg_len + 1), stride):
        chunk = logits_all[start : start + seg_len]
        if not chunk:
            continue
        avg = np.mean(np.stack(chunk, axis=0), axis=0)
        bits = [1 if float(v) > 0.0 else 0 for v in avg[:256]]
        candidates_hex.append(_bits_to_bytes(bits).hex())
    print(json.dumps({"ok": True, "device": str(device), "candidates_hex": candidates_hex}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
