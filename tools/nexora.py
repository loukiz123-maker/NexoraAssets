#!/usr/bin/env python3
"""Prepare a pinned upstream Firefox build. This is not yet NexoraBrowser."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parent.parent
LOCK = ROOT / "upstream.json"
DEFAULT_SOURCE = ROOT / "_work" / "firefox"


def upstream():
    data = json.loads(LOCK.read_text(encoding="utf-8"))
    if data.get("repository") != "https://github.com/mozilla-firefox/firefox.git":
        raise ValueError("Недопустимый адрес источника")
    if not re.fullmatch(r"FIREFOX_\d+_\d+_\d+esr_RELEASE", data.get("ref", "")):
        raise ValueError("Недопустимая метка ESR")
    if not re.fullmatch(r"[0-9a-f]{40}", data.get("commit", "")):
        raise ValueError("Недопустимый идентификатор коммита")
    return data


def command(args, cwd=None, capture=False, env=None):
    return subprocess.run(args, cwd=cwd, check=True, text=True, env=env,
                          stdout=subprocess.PIPE if capture else None).stdout


def prepare(source):
    data = upstream()
    source = Path(source).absolute()
    if source.exists() or source.is_symlink():
        raise FileExistsError(f"Путь уже существует; ничего не изменено: {source}")
    source.parent.mkdir(parents=True, exist_ok=True)
    # A failed clone is deliberately retained for inspection, never deleted.
    command(["git", "clone", "--no-checkout", "--depth", "1", "--branch", data["ref"],
             data["repository"], str(source)])
    actual = command(["git", "rev-parse", "HEAD^{commit}"], cwd=source, capture=True).strip()
    if actual != data["commit"]:
        raise ValueError(f"Коммит метки не совпадает с закреплённым: {actual}. Исходники не распакованы.")
    command(["git", "checkout", "--detach", data["commit"]], cwd=source)
    print(f"Исходники подготовлены: {source}")


def verify(source):
    data = upstream()
    source = Path(source).resolve(strict=True)
    actual = command(["git", "rev-parse", "HEAD^{commit}"], cwd=source, capture=True).strip()
    if actual != data["commit"]:
        raise ValueError("Версия исходников не совпадает с upstream.json; сборка отменена")
    changes = command(["git", "status", "--porcelain", "--untracked-files=no"], cwd=source, capture=True)
    if changes:
        raise ValueError("Обнаружены изменения отслеживаемых исходников; сборка отменена")
    if not (source / "mach").is_file():
        raise ValueError("В каталоге отсутствует mach")
    return source


def build(source):
    source = verify(source)
    env = os.environ.copy()
    env["MOZCONFIG"] = str(ROOT / "mozconfig")
    # Keep Mozilla build state within the project's ignored workspace by default.
    env.setdefault("MOZBUILD_STATE_PATH", str(ROOT / "_work" / "mozbuild"))
    print("Сборка исходного Firefox без брендинга NexoraBrowser.", flush=True)
    command([str(source / "mach"), "build"], cwd=source, env=env)
    print("Сборка завершена. Проверка запуска и сайтов выполняется отдельно.")


def smoke(source, url):
    source = verify(source)
    if url != "about:blank":
        parsed = urlsplit(url)
        if parsed.scheme not in ("https", "http") or not parsed.hostname or parsed.username or parsed.password:
            raise ValueError("Для теста укажите обычный HTTP(S)-адрес без учётных данных")
    binaries = []
    for path in source.glob("obj-*/dist/bin/firefox"):
        resolved = path.resolve()
        if resolved.is_relative_to(source) and resolved.is_file() and os.access(resolved, os.X_OK):
            binaries.append(resolved)
    if len(binaries) != 1:
        raise ValueError("Нужна ровно одна собранная исполняемая версия Firefox в obj-*/dist/bin; найдено: " + str(len(binaries)))
    profiles = ROOT / "_work" / "test-profiles"
    profiles.mkdir(parents=True, exist_ok=True, mode=0o700)
    profile = Path(tempfile.mkdtemp(prefix="firefox-smoke-", dir=profiles)).resolve()
    env = os.environ.copy()
    env["MOZ_NO_REMOTE"] = "1"
    print(f"Тестовый профиль: {profile} (не удаляется автоматически)", flush=True)
    print("Это тест исходного Firefox, не готового NexoraBrowser.", flush=True)
    command([str(binaries[0]), "--no-remote", "--profile", str(profile), url], cwd=source, env=env)


def latest_esr(refs):
    candidates = []
    for line in refs.splitlines():
        fields = line.split()
        if len(fields) != 2 or not re.fullmatch(r"[0-9a-f]{40}", fields[0]):
            continue
        match = re.fullmatch(r"refs/tags/(FIREFOX_(\d+)_(\d+)_(\d+)esr_RELEASE)", fields[1])
        if match:
            candidates.append((tuple(int(v) for v in match.groups()[1:]), match.group(1), fields[0]))
    if not candidates:
        raise ValueError("Метки ESR не найдены")
    return max(candidates)


def check_updates():
    data = upstream()
    refs = command(["git", "ls-remote", "--tags", "--refs", data["repository"],
                    "refs/tags/FIREFOX_*esr_RELEASE"], capture=True)
    _, tag, commit = latest_esr(refs)
    print(f"Закреплено: {data['ref']} ({data['commit']})")
    print(f"Наибольшая метка ESR в репозитории: {tag} ({commit})")
    if tag == data["ref"] and commit == data["commit"]:
        print("Метки совпадают. Дополнительно проверьте бюллетени безопасности Mozilla.")
    else:
        print("Метки отличаются. Проверьте поддержку ESR и бюллетени Mozilla; автоматического обновления нет.")


def doctor():
    print(f"Python: {sys.version.split()[0]}")
    for name in ("git", "python3", "cargo", "rustc", "clang", "llvm-objdump", "make", "pkg-config"):
        print(f"{name}: {shutil.which(name) or 'не найден'}")
    usage = shutil.disk_usage(ROOT)
    print(f"Свободно на диске проекта: {usage.free / (1024 ** 3):.1f} ГиБ")
    print("Mozilla рекомендует минимум 30 ГБ свободного места; зависимости и версии проверяет mach.")
    print("Никакие пакеты автоматически не устанавливаются этой командой.")


def main():
    parser = argparse.ArgumentParser(description="Подготовка экспериментальной сборки Gecko")
    parser.add_argument("action", choices=("doctor", "prepare", "build", "check-updates", "smoke"))
    parser.add_argument("--source", type=Path, default=DEFAULT_SOURCE,
                        help="каталог исходников Firefox (prepare создаёт только новый каталог)")
    parser.add_argument("--url", default="about:blank", help="HTTP(S)-адрес для ручного теста; по умолчанию пустая страница")
    args = parser.parse_args()
    try:
        if args.action == "doctor":
            doctor()
        elif args.action == "check-updates":
            check_updates()
        elif args.action == "prepare":
            prepare(args.source)
        elif args.action == "smoke":
            smoke(args.source, args.url)
        else:
            build(args.source)
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"Ошибка: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
