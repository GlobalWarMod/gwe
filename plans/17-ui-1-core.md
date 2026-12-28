# 17. UI-1: ядро GWE UI (`gwe-ui`) и перенос legacy в `gwe-ui-xray`

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Введены `UiTree`, раскладка, формирование текста, атлас и импорт XML через `gwe-ui-xray`. В отчёте есть замер UI-1.
>
> **Границы реализации**
>
> Виджеты, ввод и переходы вынесены в следующие этапы и добавлены в 19 и 22.
>
> Проверено по [`ui/tree.rs:574`](../crates/gwe-ui/src/tree.rs#L574), [`ui/text.rs:672`](../crates/gwe-ui/src/text.rs#L672).

**Дата:** 2026-12-24. `cargo test -p gwe-ui -p gwe-ui-xray` — **28 тестов (11 + 17), 0 ошибок**.

## 1. `gwe-ui-xray` (legacy, перенесён из `gwe-ui` v0)

- Все модули v0 (`xml/encoding/strings/fonts/ltx/textures/layout/atlas/draw`, bin `ui_bench`, тесты 15+2)
  перенесены без изменения логики; зависимости `quick-xml 0.41`, `ab_glyph 0.2`, `png 0.18`.
- `ui_bench D:\Games\GlobalWarRust`: 266/266 XML (25 908 узлов, 0 ошибок), 199 layout-документов,
  локализация 24 693 id (rus), 136 шрифтов, атлас 5×1024² (20 МБ), все экраны @1280×720 — 5.40 мс.

## 2. `gwe-ui` — новое ядро (UI-1 по [14-ui-architecture.md](14-ui-architecture.md))

- Зависимости: **`taffy 0.17`** (flexbox+grid), **`parley 0.14` + `swash 0.2.11`** (шейпинг/растеризация;
  выбраны вместо cosmic-text — parley собрался на Rust 1.97.1 MSVC и дал нужные цифры); bin `ui_core_bench`.
- Модули:
  - `units.rs`: `Dimension { Auto, Dp, Percent, Vw, Vh }`, `UiScale::from_viewport` (база 1920×1080,
    `min(w/1920, h/1080) × user`, user 0.75–2.0), `Rect`.
  - `style.rs`: `Color`, `EdgeInsets`, `Border`, `TextStyle/TextAlign/TextWrap`, `Style`,
    `StyleOverride`, `State { Normal, Hover, Pressed, Focus, Disabled }`, `Tokens`/`Theme`.
  - `tree.rs`: `NodeId`, `UiTree`/`UiNode`, `NodeKind { View, Text, Image, Button, Spacer }`,
    `FlexProps` (flex/grid, direction/wrap/gap/align/justify, width/height/min/max, grow/shrink,
    aspect, grid-треки), `Anchor` (6×6 + offset), `When { Min/MaxWidth/Height }` + `when_style`,
    билдеры `view/text/image/button/spacer`, `set_state/set_style/set_flex/set_text/mark_dirty`,
    `hit_test`, `focus_next/focus_prev/focus_first/focus_order`.
  - `layout.rs`: `LayoutEngine` на `TaffyTree` с переиспользованием буферов; кэш по
    `(revision, viewport, user_scale)`, `UiLayout { rects, visible, viewport, scale }`, счётчики
    `layout_count/cache_hits/last_layout_us`; anchor-пост-проход; measure текста через `TextShaper`.
  - `text.rs`: `FontBook` (файлы/каталог/байты, семейство из fontique), `TextShaper` — parley-шейпинг
    с фолбэком семейств, word-wrap, ellipsis, кэш шейпинга `(text,family,size,weight,width,flags)` и
    глифов `(font,px,glyph_id)`; `GlyphAtlas` — RGBA8-страницы 1024² (2048² для крупных), группы страниц
    на квантованный размер шрифта.
  - `draw.rs`: `UiVertex { pos, uv, color, radius, mode }` (`MODE_QUAD/SOLID/TEXT`, `__white` для solid),
    `TextureBatch`, `TextBatch`, `UiDrawList::build/build_into/reset` — батчи по имени текстуры/странице
    атласа, 9-slice = 9 квадов, фон/рамка 4 квада/радиус в вершине, scratch-буферы без аллокаций.
- Тесты (`tests/gwe_ui_core.rs`, фикстура DroidSans.ttf): адаптивность на 4 разрешениях (якоря/проценты/
  grow/breakpoints), DPI/user scale, 9-slice UV, шейпинг кириллицы+латиницы/wrap/ellipsis/атлас/фолбэк,
  тема/состояния, hit-test/фокус, кэш/dirty, grid, smoke на реальном шрифте GW (при наличии корня).

## 3. Бенч `ui_core_bench` (190 узлов, 69 шрифтов, release)

| Разрешение (scale) | layout (холодн./warm/кэш) | draw (холодн./warm) | verts / idx | батчи tex/text | глифы | атлас |
|---|---|---|---|---|---|---|
| 1280×720 (0.667) | 1.82 / **0.151** / 0.005 мкс | 6.78 / **0.030** мс | 3512 / 5268 | 5 / 7 | 727 | 7 стр., 29.4 МБ |
| 1920×1080 (1.0) | 1.13 / **0.142** / 0.004 мкс | 4.60 / **0.031** мс | 3512 / 5268 | 5 / 7 | 727 | 12 стр., 50.3 МБ |
| 2560×1080 (1.0) | 0.154 / **0.126** / 0.004 мкс | 0.052 / **0.030** мс | 3580 / 5370 | 5 / 7 | 743 | 12 стр., 50.3 МБ |
| 3840×2160 (2.0) | 1.14 / **0.145** / 0.004 мкс | 5.80 / **0.031** мс | 3580 / 5370 | 5 / 7 | 743 | 18 стр., 75.5 МБ |

- Цели UI-1 выполнены: layout warm 0.13–0.15 мс (≤0.3), draw warm 0.03 мс (≤0.5), **0 аллокаций** на
  повторной сборке (cold — первичный шейпинг/растеризация). Дамп `w7_ui_core.json` в scratch.

## 4. Ограничения v0 и что дальше

- Не вошло: анимации/твины, виджеты `Slider/Checkbox/Scroll/List(virtual)/Tabs/Modal/Tooltip`, скролл и
  clip/scissor в draw list/hit-test, rich-text спаны, градиенты/тени, SDF-шейдер (радиус уже в
  `UiVertex.radius`), Lua-биндинги, `fonts.ltx` (остался в legacy). Порядок отрисовки: все текстуры
  (сгруппированы по имени), затем весь текст (по страницам атласа). Страницы атласа ~4 МБ на каждый
  квантованный размер шрифта (50–75 МБ на 4 разрешениях в одном прогоне — атлас стоит кэшировать/чистить
  при смене DPI).
- Готово для UI-2: `UiDrawList` (вершины `pos/uv/color/radius/mode`, `TextureBatch`/`TextBatch`,
  `AtlasPage` RGBA8, `SOLID_TEXTURE="__white"`, 9-slice уже разбит) → конвертируется в
  `gwe_render::UiFrame` без изменений рендера.
- Готово для UI-3: `hit_test`, фокус, `set_state`/`state_styles`, `When`/`when_style`, `mark_dirty`, кэш.
