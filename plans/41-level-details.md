# 41. `level.details` — чтение и рендер деталей (трава/мелкий декор)

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> `DetailsSystem`, `DetailsFile`, атлас, декомпрессия и инстансинг травы реализованы. Есть тест отрисовки в deferred через прозрачный проход.
>
> **Границы реализации**
>
> Запись деталей в GBuffer рассматривалась как альтернативный вариант.
>
> Проверено по [`app/details.rs:559`](../crates/gwe-app/src/details.rs#L559).

**Исходный статус:** рекон выполнен (2026-12-24), запрошено владельцем: «нужно реализовать чтение и рендер деталей
`level.details`». Полный рекон — scratch `details-brief.md` (+ скрипты `det\p1..p11.py`). Реализация — после
внешних шейдеров (`plans/42`, освобождает `gwe-render`).

## 1. Формат файла (проверено на `D:\Games\GlobalWarRust\levels\factory\level.details`, 1 475 324 Б)

Контейнер X-Ray: чанки `u32 id, u32 size, payload`, могут идти в любом порядке — у factory **заголовок
в конце** (id 0 @1 475 292), objects (id 1) @0 (25 660 Б), slots (id 2) @25 668 (1 449 616 Б) → парсить сканом.

- **Header (id 0, 24 Б):** `version=3`, `obj_count`, `offs_x`, `offs_z`, `size_x`, `size_z` (сетка слотов в
  единицах 2 м). Factory: 49 моделей, 151/150/301/301 → 90 601 слот (602×602 м, x∈[-302,298], z∈[-300,300]).
- **Objects (id 1):** `obj_count` моделей `CDetail`:
  - `stringZ shader` (`details\blend` | `details\set`), `stringZ texture` (всегда `build_details`),
    `u32 flags` (0x1 = `DO_NO_WAVING`), `f32 min_scale`, `f32 max_scale`,
  - `u32 nv`, `u32 ni`, вершины `nv × 20 Б` (pos xyz f32 + uv f32×2, без нормалей), индексы `ni × u16`.
  - Factory: 49 моделей, 961 вершина, 1857 индексов; `blend` 40 (`flags=1` у 8), `set` 9 (`flags=1` у 3);
    **никаких OGF** — вся геометрия внутри файла, одна общая текстура-атлас `build_details.dds`
    (`levels\factory\build_details.dds`, 1024² DXT3/BC2, без мипов — сгенерировать BC-мипы).
- **Slots (id 2):** каждая ячейка — 4×4 слота, слот 16 Б (`u32`×4): `y_base` 12 бит (`raw*0.2 - 200`),
  `y_height` 8 бит (`raw*0.1`), `id0..id3` по 6 бит (`0x3F` = пусто), `c_dir` 4 бит, `c_hemi` 4 бит,
  `c_rgb` 12 бит (не использовать), `palette[4]` × u16 (uint4: **alpha-веса плотности**, не LOD).
  Factory: заняты все 90 601 слот, 656/362 404 пустых sub-id; `y_base` −200..18.4 м, `y_height` медиана 0.4 /
  p90 1.2 / max 6.0 м; `c_hemi` ср. 4.74/15, `c_dir` ср. 2.48/15.

## 2. Как рендерит X-Ray (что воспроизводим)

- **Декомпрессия слота:** `d_size = ceil(2 / r__detail_density)` (default 0.6 → 4 → 16 точек на слот 4×4),
  билинейная alpha по `palette` углов ячейки, дизеринг 16×16 (Bayer); на точку — один прошедший
  sub-id; `scale = rand(min*0.5, max*0.9) * r__detail_height`, yaw 0..2π; `y` — рейкаст вниз по cform
  (в GWE допустимо `y_base` без рейкаста — ошибка ≤0.2 м; проверить визуально).
- **Кэш/видимость:** `r__detail_radius = 49` (dm_size 24), `dm_fade = 47.5 м`; frustum по блокам 4×4 слота,
  `dist² > fade²` — пропуск; `alpha = clamp((d²−1)/(fade²−1))` → `scale *= (1−alpha)`; отсечение, когда
  `ssa = (scale·R)²/d²` ниже порога (`ps_r__ssaDISCARD=3.5`); при большом `ssa` — качание ветром.
- **Рендер:** один VB, у модели до `hw_BatchSize` (61) копий вершин, draw calls = `Σ ceil(N_i/61)` (≈177 на
  вид в factory); три прохода (wave1, wave2, still). Шейдер: `pos = M_inst · local`; нормаль синтезируется
  `N = normalize(pos − inst_pos + (0,0,0.75,→y))`; ветер `pos.xz += dir·(H·dp)` с
  `dp = frac(calc_cyclic(dot(pos,wave)))`, `wave = (1/5,1/7,1/3,time)/(2π)` и `(1/3,1/7,1/5,time)/(2π)`
  (константы `system.ltx [details]` normal/fast); UV из вершины (атлас); свет из слота (`c_sun`/`c_hemi`),
  не из лайтмапы; PS: `clip(base.a − 96/255)`, цвет `light · base · 2`.
- **Объёмы factory:** 476 724 инстанса на уровень (5.26/слот); в радиусе 47.5 м ≈ **9 200 инстансов
  (227 k вершин, 115 k треугольников)**; 40 м ≈ 6.6 k, 60 м ≈ 14.9 k; активных моделей 40 из 49.
  Запекание всего уровня (11.7 M вершин / 445 МБ) — неприемлемо → **инстансинг на GPU**.

## 3. Дизайн GWE

1. **Парсер** `crates/gwe-assets-xray/src/details.rs`: `DetailsFile::parse(bytes)` → `DetailModel` (shader,
   texture, flags, min/max scale, verts, indices), `DetailSlot` (распаковка битовых полей), `decompress_slot`
   (порт дизеринга/билинейной alpha, детерминированный PRNG), `DetailInstance` (позиция, scale, yaw,
   hemi, sun, wave/no_wave). Тесты: factory 49/90 601 / 961 verts / 1857 indices, сверка dither с таблицей
   X-Ray (`bwdithermap(2)`), пустые слоты/`0x3F`, `y_base/y_height` диапазоны, `details\*` имена.
2. **Приложение** `crates/gwe-app/src/details.rs`: `DetailsSystem::load(root, level, renderer)` — читает
   `level.details` + `levels\<level>\build_details.dds` (как BC2-текстуру с генерёнными мипами; уже
   находится `LevelTextures::build_details`, но в `LevelAssets.textures` не попадает — включить).
   `update(renderer, views)`: сбор инстансов в радиусе `--detail-radius` (default 30–45 м) и по
   frustum-блокам, fade `dist`, порог `ssa`, `apply wind`; вызывается рядом с `cull.update`
   (`main.rs:1931/2951`). Флаги: `--details on|off`, `--detail-radius <м>`, `--detail-density <0.6…>`,
   `--detail-height <1.0>` (масштаб высоты/качания).
3. **Рендер** `crates/gwe-render/src/details_wgsl.rs` (новый `.wgsl` в шейдерной папке — после `plans/42`):
   `details_wgsl_for(hdr)` через общий `assemble` (group 0 = `world_layout`, group 1 = атлас+сэмплер, group 2 =
   shadow), VB0 24 Б `{pos, uv, frac}` (статическая геометрия одной модели-батча), VB1 32 Б/инстанс
   `{pos, scale, yaw, hemi, sun, wave}`; `Renderer::set_details`, `set_details_view` (переиспользуемые
   per-view буферы, ≤40 draw/вид), пайплайн рядом с `world_pipeline` (`renderer.rs:1914-1982`), запись в
   `record_scene` после `record_world_pass(..., false)` (`renderer.rs:7493`). В `--deferred` — либо
   отдельный GBuffer-вариант с теми же 3 выходами (G0/G1/G2), либо детали только в forward (пометить
   ограничением, если решим отложить).
4. **Бюджет:** ~40 draw/вид (~80–90/кадр против 177 у X-Ray), 300–400 КБ инстансов/вид, CPU ~0.2–0.4 мс,
   память 15 МБ (атлас+мипы) + 1.4 МБ файл; GPU +0.05–0.15 мс (трава пиксели не перекрывают).
5. **Риски/ограничения:** детали не видны сквозь стены при портальном куллинге (нет HOM) — держать радиус
   25–30 м по умолчанию; проверить альбедо (`*2.0` X-Ray) визуально; мипы атласа обязательны (иначе мыло/
   алиасинг); `y` без рейкаста (ошибка ≤0.2 м) — при необходимости рейкаст по cform в `DetailsSystem`.

## 4. Приёмка

- Тесты: парсер/декомпрессия (factory, отсутствие файла — skip с сообщением), детерминизм PRNG, dither-таблица,
  WGSL naga-валидация, `Materials` резолв `build_details`, лимиты (пустой/битый файл не паникует).
- Реальные прогоны (release): `--level factory --frames 30 --no-vsync` (exit 0, WARN не больше прежних),
  `--details off` = прежний кадр бит-в-бит; `--details on` — скриншоты `w22_details_*.png` (крупный план
  земли, средний, общий); frame-metrics diff on/off (ожидаем заметных изменений на земле ~5–15 % пикселей);
  `--profile metrics`: GPU-пасс деталей и total ≤ +0.15 мс; FPS `--play --frames 240 --no-vsync` без падения
  (≤1 %), headless 1000/10k без изменений; проверить вид в `--deferred` (если реализовано).
- Документация (русский): `docs/render.md` новый подраздел «Детали `level.details`» (формат, дизеринг,
  инстансинг, флаги, бюджет), `docs/changelog.md` («Добавлено»), строка флагов в README/доке.
