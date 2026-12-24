# Переходы NexoraAssets

Библиотека переходов для NexoraStudio. Каждый переход — один JSON-файл в `presets/`, без кода.

## Список

| id | Название | Категория | Длительность | Кривая |
|---|---|---|---|---|
| `crossfade` | Кроссфейд | dissolve | 1.0 с | ease-in-out cubic |
| `blur_dissolve` | Растворение через размытие | dissolve | 1.2 с | ease-in-out sine |
| `slide_left` | Слайд влево | push | 0.8 с | ease-in-out cubic |
| `slide_right` | Слайд вправо | push | 0.8 с | ease-in-out cubic |
| `slide_up` | Слайд вверх | push | 0.8 с | ease-in-out cubic |
| `slide_down` | Слайд вниз | push | 0.8 с | ease-in-out cubic |
| `zoom_punch` | Зум-удар | zoom | 0.6 с | ease-in-out cubic |
| `whip_pan` | Вип-пан | motion | 0.4 с | ease-in-out cubic |
| `light_leak` | Световая засветка | light | 1.5 с | ease-in-out sine |
| `dip_white` | Засветка до белого | flash | 1.0 с | ease-in-out sine |
| `dip_black` | Затемнение до чёрного | flash | 1.0 с | ease-in-out sine |
| `glitch` | Глитч | glitch | 0.5 с | linear |

Кривые: `linear`, `ease_in_out_cubic`, `ease_in_out_sine`, `ease_out_expo`. Выбирается в пресете или флагом `--easing`.

## Формат пресета

```json
{
  "id": "crossfade",
  "name": "Кроссфейд",
  "description": "…",
  "category": "dissolve",
  "duration": 1.0,
  "easing": "ease_in_out_cubic",
  "vars": { "S": "…" },
  "filter": "[a][b]blend=all_expr='A*(1-{E_T})+B*{E_T}'[v]"
}
```

- `id` совпадает с именем файла.
- Входы: `[a]` — исходящий клип, `[b]` — входящий, оба обрезаны до `duration` и приведены к кадру проекта. Выход — метка `[v]`.
- Подстановки: `{D}` длительность, `{W}`/`{H}` размер кадра, `{FPS}` частота, `{E_t}` / `{E_T}` — прогресс с кривой по переменной времени (`t` в overlay/scale, `T` в blend/geq), `{K_T}` — `sin(π·прогресс)` для пика размытия или вспышки. Дополнительные выражения задаются в `vars`.
- Выражения с запятыми заключаются в одинарные кавычки.

## Рендер и проверка

Нужен `ffmpeg` (Arch: `sudo pacman -S ffmpeg`).

```sh
python3 tools/render_transition.py --list
python3 tools/render_transition.py glitch --out renders/glitch.mp4
python3 tools/render_transition.py slide_left --a clip1.mp4 --b clip2.mp4 --out renders/s.mp4 --duration 0.6
python3 tools/render_transition.py --all renders/previews --width 640 --height 360
python3 -m unittest discover -s tests -v
```

Тесты проверяют пресеты, подстановки и реальный рендер каждого перехода (если найден ffmpeg, либо путь в `NEXORA_FFMPEG`).

## Ограничения

- Переходы рассчитаны на один кадр проекта: 1920×1080 при 30 FPS по умолчанию; меняется флагами.
- Вип-пан и слайды используют overlay с тестовым чёрным фоном; при интеграции в NexoraStudio фон должен совпадать с цветом проекта.
- Глитч и засветка — процедурные; случайность детерминирована по времени кадра, поэтому повторный рендер даёт тот же результат.
- Визуальное качество на реальных исходниках не оценивалось; до релиза нужен просмотр на материалах NexoraStudio.
