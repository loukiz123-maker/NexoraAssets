#!/usr/bin/env python3
"""Рендер переходов NexoraAssets через FFmpeg.

Каждый переход описан JSON-пресетом в transitions/presets/. Скрипт собирает
filter_complex: вход 0 — хвост исходящего клипа, вход 1 — начало входящего,
на выходе ровно `duration` секунд перехода.

Только стандартная библиотека Python. Нужен ffmpeg в PATH или путь в
переменной окружения NEXORA_FFMPEG.

Примеры:
  python3 tools/render_transition.py --list
  python3 tools/render_transition.py crossfade --out /tmp/crossfade.mp4
  python3 tools/render_transition.py slide_left --a a.mp4 --b b.mp4 --out out.mp4 --duration 0.6 --easing ease_out_expo
  python3 tools/render_transition.py --all /tmp/transition-previews --width 640 --height 360
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PRESET_DIR = ROOT / "transitions" / "presets"

# Кривые прогресса. {p} заменяется на выражение прогресса 0..1.
EASINGS = {
    "linear": "{p}",
    "ease_in_out_cubic": "if(lt({p},0.5),4*{p}*{p}*{p},1-pow(-2*{p}+2,3)/2)",
    "ease_in_out_sine": "(1-cos(PI*{p}))/2",
    "ease_out_expo": "if(gte({p},1),1,1-pow(2,-10*{p}))",
}

REQUIRED_KEYS = ("id", "name", "description", "category", "duration", "easing", "filter")
PLACEHOLDER = re.compile(r"\{[A-Za-z_]+\}")
DURATION_RANGE = (0.1, 10.0)


def ease_expr(easing, var, duration):
    """Выражение eased-прогресса по переменной времени `var` (t или T)."""
    progress = f"min(1,max(0,{var}/{duration:g}))"
    return "(" + EASINGS[easing].replace("{p}", progress) + ")"


def validate_preset(preset, path):
    missing = [key for key in REQUIRED_KEYS if key not in preset]
    if missing:
        raise ValueError(f"{path.name}: нет полей {', '.join(missing)}")
    if path.stem != preset["id"]:
        raise ValueError(f"{path.name}: id должен совпадать с именем файла")
    if preset["easing"] not in EASINGS:
        raise ValueError(f"{path.name}: неизвестная кривая {preset['easing']!r}")
    low, high = DURATION_RANGE
    if not low <= float(preset["duration"]) <= high:
        raise ValueError(f"{path.name}: duration вне диапазона {low}..{high} с")
    if "[v]" not in preset["filter"]:
        raise ValueError(f"{path.name}: filter должен выводить метку [v]")


def load_presets(directory=PRESET_DIR):
    presets = {}
    for path in sorted(Path(directory).glob("*.json")):
        preset = json.loads(path.read_text(encoding="utf-8"))
        validate_preset(preset, path)
        if preset["id"] in presets:
            raise ValueError(f"повторяющийся id перехода: {preset['id']}")
        presets[preset["id"]] = preset
    return presets


def expand(text, ctx):
    """Подставляет {ключи} из ctx, пока есть что подставлять."""
    for _ in range(10):
        new = text
        for key, value in ctx.items():
            new = new.replace("{" + key + "}", value)
        if new == text:
            break
        text = new
    leftover = PLACEHOLDER.findall(text)
    if leftover:
        raise ValueError(f"неподставленные поля: {', '.join(sorted(set(leftover)))}")
    return text


def build_graph(preset, *, width, height, fps, duration, easing):
    """Возвращает полный filter_complex для пресета."""
    ctx = {
        "D": f"{duration:g}",
        "W": str(width),
        "H": str(height),
        "FPS": str(fps),
        "E_t": ease_expr(easing, "t", duration),
        "E_T": ease_expr(easing, "T", duration),
        "K_T": "sin(PI*{E_T})",
    }
    ctx.update(preset.get("vars", {}))
    prep = (
        f"[0:v]trim=duration={ctx['D']},setpts=PTS-STARTPTS,scale={width}:{height},"
        f"setsar=1,fps={fps},format=yuv420p[a];"
        f"[1:v]trim=duration={ctx['D']},setpts=PTS-STARTPTS,scale={width}:{height},"
        f"setsar=1,fps={fps},format=yuv420p[b];"
    )
    return prep + expand(preset["filter"], ctx)


def find_ffmpeg():
    path = os.environ.get("NEXORA_FFMPEG") or shutil.which("ffmpeg")
    if not path:
        raise SystemExit("ffmpeg не найден: установите пакет ffmpeg или задайте NEXORA_FFMPEG")
    return path


def render(preset_id, out, *, a=None, b=None, width=1920, height=1080, fps=30,
           duration=None, easing=None, ffmpeg=None, presets=None):
    """Рендерит переход в файл out и возвращает путь к нему.

    Если a и b не заданы, используются тестовые источники (testsrc2 и smptebars).
    """
    presets = presets or load_presets()
    if preset_id not in presets:
        raise KeyError(f"нет перехода {preset_id!r}; список: --list")
    preset = presets[preset_id]
    duration = float(duration or preset["duration"])
    easing = easing or preset["easing"]
    if easing not in EASINGS:
        raise ValueError(f"неизвестная кривая {easing!r}")
    ffmpeg = ffmpeg or find_ffmpeg()

    graph = build_graph(preset, width=width, height=height, fps=fps,
                        duration=duration, easing=easing)
    if a and b:
        inputs = ["-i", str(a), "-i", str(b)]
    else:
        src_len = f"{duration + 0.5:g}"
        inputs = [
            "-f", "lavfi", "-t", src_len, "-i", f"testsrc2=size={width}x{height}:rate={fps}",
            "-f", "lavfi", "-t", src_len, "-i", f"smptebars=size={width}x{height}:rate={fps}",
        ]
    out = Path(out)
    out.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error", "-y", *inputs,
        "-filter_complex", graph, "-map", "[v]",
        "-c:v", "libx264", "-preset", "medium", "-crf", "18", "-pix_fmt", "yuv420p",
        str(out),
    ]
    subprocess.run(cmd, check=True)
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("preset", nargs="?", help="id перехода из transitions/presets")
    parser.add_argument("--list", action="store_true", help="показать все переходы")
    parser.add_argument("--all", metavar="DIR", help="отрендерить все переходы в DIR")
    parser.add_argument("--out", help="файл результата для одного перехода")
    parser.add_argument("--a", help="исходящий клип (по умолчанию тестовый источник)")
    parser.add_argument("--b", help="входящий клип (по умолчанию тестовый источник)")
    parser.add_argument("--duration", type=float, help="длительность перехода, с")
    parser.add_argument("--easing", choices=sorted(EASINGS), help="кривая прогресса")
    parser.add_argument("--width", type=int, default=1920)
    parser.add_argument("--height", type=int, default=1080)
    parser.add_argument("--fps", type=int, default=30, choices=[24, 25, 30, 50, 60])
    args = parser.parse_args(argv)

    presets = load_presets()
    if args.list:
        for pid, p in presets.items():
            print(f"{pid:18} {p['duration']:>4}s  {p['easing']:18} {p['name']}")
        return 0
    if args.all:
        for pid in presets:
            path = render(pid, Path(args.all) / f"{pid}.mp4", width=args.width, height=args.height,
                          fps=args.fps, presets=presets)
            print(path)
        return 0
    if not args.preset or not args.out:
        parser.error("укажите id перехода и --out (или --list / --all)")
    path = render(args.preset, args.out, a=args.a, b=args.b, width=args.width, height=args.height,
                  fps=args.fps, duration=args.duration, easing=args.easing, presets=presets)
    print(path)
    return 0


if __name__ == "__main__":
    sys.exit(main())
