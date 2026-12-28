# UI GWE: ядро `gwe-ui`, экраны, оверлеи и Lua UI

Подсистема UI движка GWE (решение D19, `plans/14-ui-architecture.md`). Состоит из трёх
слоёв, которые не смешиваются:

1. **`gwe-ui`** — собственный **retained** UI: дерево узлов → раскладка (`taffy`) →
   шейпинг текста (`parley` + `swash`) и глифовый атлас → POD-список отрисовки
   (`UiDrawList`). Никаких GPU/wgpu-типов внутри (контракт R10), крейт не знает про
   `gwe-render`.
2. **`gwe-ui-xray`** — legacy-импортёр UI-экранов GlobalWar в формате X-Ray XML
   (`--ui`). Только статичная картинка: текстуры + текст, без ввода.
3. **`gwe-app`** — владелец состояния и UI-прохода рендера: `UiScreen` (legacy XML),
   `LuaUiApp` (Lua-экраны `gwe.ui.*`), `HudApp`, `DialogApp`, `ConsoleApp`,
   `OverlayPanels` (консоль + статистика). Всё сводится в один `gwe_render::UiFrame`.

Смежные документы: `docs/render.md` (UI-пасс в рендере, шейдеры, `UiFrame`),
`docs/console.md` (реестр CVars, команды консоли), `docs/lua_api.md` (Lua API движка;
раздел `gwe.ui` в нём пока не описан — см. §6).

---

## 1. Архитектура

### 1.1 Крейты и границы (R10)

| Крейт | Роль | Зависимости |
|---|---|---|
| `gwe-ui` (`crates/gwe-ui`) | дерево виджетов, стили/темы, раскладка, текст + атлас, hit-test, фокус, `UiDrawList` | `taffy 0.17` (flexbox, grid, calc, content_size), `parley 0.14`, `swash 0.2` |
| `gwe-ui-xray` (`crates/gwe-ui-xray`) | парсинг X-Ray XML, `configs/fonts.ltx`, строковые таблицы, `textures_descr`, `color_defs.xml` → `UiLayout`/`UiDrawList` | `ab_glyph 0.2`, `png 0.18`, `quick-xml 0.41` |
| `gwe-render` (`crates/gwe-render/src/ui.rs`) | POD-кадр `UiFrame` → GPU-квады UI-пасса | `gwe-rhi` |
| `gwe-lua-api` (`crates/gwe-lua-api/src/ui/**`) | Lua-биндинги `gwe.ui.*` (экраны, виджеты, темы, hot-reload) | `gwe-ui`, `mlua` |
| `gwe-app` | хосты экранов и оверлеев, ввод, синхронизация с геймплеем | все перечисленные |

Пайплайн `gwe-ui` (см. `crates/gwe-ui/src/lib.rs:7-15`):

```
UiTree (view/text/image/button/spacer/scroll/virtual_list/slider/checkbox/tabs/modal/tooltip)
  → LayoutEngine::layout(tree, shaper, viewport, user_scale)  → UiLayout (пиксельно-физические rect)
  → UiDrawList::build_into / build_cached(tree, layout, shaper) → вершины/индексы/батчи/clips
  → hit-test и обход фокуса живут на UiTree (+ UiLayout)
```

`UiLayout` (`crates/gwe-ui/src/layout.rs:25-40`) хранит: `rects`, `visible`
(флаг + брейкпоинт `when` + предки), `scroll_content`, `scroll_offsets`,
`scroll_content_x`, `scroll_offsets_x`, `viewport`, `scale`.

Кэши и счётчики:
- `LayoutEngine` (`layout.rs:133-146`): кэш по ключу `(tree.revision(), viewport, user_scale)`,
  счётчики `layout_count`, `cache_hits`, `last_layout_us`, `last_hit_us`;
  `invalidate()` сбрасывает кэш.
- `UiDrawList::build_cached` (`draw.rs:258-279`): ключ `(revision, visual_revision, viewport, scale)`,
  счётчики `build_count`, `build_cache_hits`.
- `UiTree::revision()` меняется при изменениях, влияющих на раскладку;
  `visual_revision()` — только на визуальные (hover/anim), чтобы не пересчитывать layout.

### 1.2 Единицы, масштаб, брейкпоинты

`crates/gwe-ui/src/units.rs`:
- `Dimension`: `Auto`, `Dp(f32)`, `Percent(0..=100)`, `Vw`, `Vh`.
- `UiScale`: `BASE_WIDTH = 1920`, `BASE_HEIGHT = 1080`,
  `adaptive = min(w/1920, h/1080).max(0.1)`, пользовательский множитель зажимается в
  `0.75..=2.0` (`MIN_USER_SCALE..=MAX_USER_SCALE`), `scale = adaptive * user_scale`.
  Проверено тестами (`units.rs:194-213`): 1920×1080 → 1.0, 1280×720 → 0.6667,
  2560×1080 → 1.0, 3840×2160 → 2.0.
- **Важно:** весь `gwe-app` всегда передаёт `user_scale = 1.0`
  (`ui_lua_app.rs:639,812`, `overlays_ui.rs:141,198`, `hud_app.rs:614`,
  `dialog_app.rs:464`) — пользовательского множителя масштаба UI в приложении и в
  cvar'ах сейчас нет, остаётся только адаптив по разрешению.
- Брейкпоинты `When::MinWidth/MaxWidth/MinHeight/MaxHeight` (`tree.rs:161-178`),
  предикат `layout::when_matches` (`layout.rs:734`), стилевая заплатка при активном
  брейкпоинте — `NodeProps::when_style` (`layout.rs:740`, `style.rs:409-413`
  `Theme::resolve_with`). Узел с невыполненным `when` считается невидимым
  (`layout.rs:221-222`).

### 1.3 Темы, токены, состояния

`crates/gwe-ui/src/style.rs`:
- `State`: `Normal`, `Hover`, `Pressed`, `Focus`, `Disabled` (`State::COUNT = 5`,
  `State::ALL`).
- `Tokens` (24 поля) с дефолтной палитрой (`style.rs:331-360`): background `#0e1016`,
  surface `#181c24`, surface_alt `#262c3a`, primary `#c6983e`, primary_hover `#e0b252`,
  primary_pressed `#a0782e`, text `#e6eaf0`, text_muted `#949caa`, border `#4c566a`,
  accent `#569cd6`, focus_ring `#7ab4f0`, disabled_bg `#30343c`, disabled_text `#6e7480`;
  `font_family = "DroidSans"`, размеры 12/16/24 dp, spacing 4/8/12/16 dp,
  radius 4/8/12 dp.
- `Theme::button_style(state)` — стиль кнопки по состоянию; `Theme::resolve_with(node, extra)`
  собирает эффективный `ResolvedStyle` в порядке: тема (для `Button` — `button_style`,
  для `Scroll/VirtualList/Slider/Checkbox/Tabs/Tooltip` — дефолты из `style.rs:459-504`)
  → inline-`StyleOverride` узла → `when_style` брейкпоинта → state-патч узла.
  Возвращается заимствованный `ResolvedStyle<'a>` (горячий путь без аллокаций).
- `Theme` на данный момент = только `tokens`; каталога файлов-ассетов темы нет —
  цвета/метрики в коде, картинки подключаются узлами `Image`.

### 1.4 Текст и глифовый атлас

`crates/gwe-ui/src/text.rs`:
- Шейпинг `parley` + HarfRust, растеризация `swash`; кэш шейпинга по
  `(text, family, size, weight, width, flags)` плюс сигнатура стилей для rich-text
  `TextRun`; кэш битмапов по `(font, size, glyph id)`.
- Страницы атласа — RGBA8 `1024×1024` (`ATLAS_PAGE_SIZE`), для крупных глифов
  `2048×2048` (`ATLAS_LARGE_PAGE_SIZE`); отдельная группа страниц на квантованный
  размер шрифта. Пиксели белые, покрытие в альфе.
- Каждая страница несёт ревизию: хост забирает только изменённые —
  `TextShaper::atlas_info(since_rev)`, `dirty_pages_since`, `dirty_page_updates_since`,
  `atlas_page_revisions`, `page_pixels_since` (`text.rs:511-600`).
- `FontBook`: `add(family, bytes)`, `load_file(path)`, `load_dir(dir)`; шрифты грузит
  хост (в `gwe-app` — TTF/OTF из `<gamedata>/fonts`, `ui_lua_app.rs:338-350`; если
  шрифтов 0 — предупреждение в лог «text will not render»).
- `TextRun { text, color, size_scale, weight }` — цветные/увеличенные фрагменты
  (используют HUD-попапы, консоль, `TextShaper::shape_runs`).

### 1.5 `UiDrawList` — POD-список отрисовки

`crates/gwe-ui/src/draw.rs`. Публичные поля (`draw.rs:144-160`):

| Поле | Смысл |
|---|---|
| `vertices`, `indices` | общий вершинный/индексный буфер (треугольники) |
| `texture_batches` | `TextureBatch { texture: String, index_range }`, идут первыми |
| `text_batches` | `TextBatch { atlas_page: u32, index_range }`, после текстур |
| `clips` | `ClipRange { rect, index_range }` — scissor-диапазоны |
| `warnings` | предупреждения сборки/шейпинга |
| `glyph_quads`, `quad_count` | число глифовых и обычных квадов |
| `build_count`, `build_cache_hits` | счётчики полных сборок/попаданий кэша |

Формат вершины `UiVertex`: `pos: [f32;2]` (пиксели, начало в левом верхнем углу),
`uv: [f32;2]`, `color: [f32;4]` (straight RGBA), `radius: f32` (пиксели, для SDF),
`mode: u32`.

Режимы (`draw.rs:41-53`): `MODE_QUAD = 0` (текстурный/9-slice квад),
`MODE_SOLID = 1` (сплошной цвет через 1×1 текстуру `SOLID_TEXTURE = "__white"`),
`MODE_TEXT = 2` (глиф), `MODE_SDF = 3` (скруглённый прямоугольник, `radius > 0`).
Батч никогда не смешивает режимы: группировка по `(texture, mode)` в порядке первого
появления; фон/бордер/подсветка с ненулевым радиусом уходят в `MODE_SDF`, квадратные —
в `MODE_SOLID`.

Порядок отрисовки: обход дерева в pre-order → слой текстур → слой текста →
второй проход для overlay-узлов (`Modal`, `Tooltip`, `NodeKind::is_overlay`,
`tree.rs:213-219`). Буферы и пул строк переиспользуются между сборками: после
«разогрева» пересборка без аллокаций (проверяется `src/bin/ui_core_bench.rs` со
счётчиком аллокаций).

Клиппинг: только прямоугольный scissor; вложенные клипы пересекают прямоугольники
(`draw.rs:26-29`), квады вне клипа отсекаются до эмиссии (дешёвый скролл).

9-slice: `ImageData { texture, texture_size, nine_slice: [f32;4] (left, top, right,
bottom в dp), tint }` (`tree.rs:180-188`), построители `texture_size()`,
`nine_slice()`, `tint()`; геометрия — `emit_nine_slice_quads` (`draw.rs:1664-1677`),
максимум 9 квадов, нулевые поля = обычный квад.

### 1.6 UI-пасс рендера

`crates/gwe-render/src/ui.rs` (POD, без зависимости от `gwe-ui`):
- `UiVertex` — те же 5 полей; `UI_VERTEX_STRIDE = 40` байт, `UI_VERTEX_FLOATS = 10`,
  `UI_MODE_SDF = 3` (совпадает с `gwe_ui::draw::MODE_SDF`).
- `UiFrame { vertices, indices, batches: Vec<UiBatch>, clips: Vec<UiClip> }`;
  `UiBatch { index_range, texture: u32 }`; `UiClip { rect: [f32;4], index_range }`.
  `UiFrame::validate(texture_count)` проверяет кратность 3, индексы, батчи, клипы.
- `UiDrawCmd` — заранее разрешённые команды (scissor уже зажат в пиксели).
- Вызовы рендера: `Renderer::set_ui_textures(Vec<WorldTexture>)`
  (`crates/gwe-render/src/renderer.rs:6381`) и `Renderer::set_ui_frame(Option<UiFrame>)`
  (`renderer.rs:6450`).
- Шейдер `shaders/gwe/ui.wgsl`: bindings — `0` uniform размера вьюпорта, `1` текстура,
  `2` сэмплер; вершинный шейдер переводит пиксельные координаты в NDC; фрагментный
  умножает тексель на цвет вершины, а при `mode >= 3` считает SDF скруглённого
  прямоугольника (размер квада восстанавливается из `dpdx/dpdy` по UV) с однопиксельным
  аналитическим сглаживанием. Блендинг — source-over по straight alpha.
- Legacy-кадры (`--ui`) несут `radius = 0`, `mode = 0` и пустые `clips`
  (`crates/gwe-app/src/ui_app.rs:355-373`).

### 1.7 Хосты в `gwe-app`

- **`UiScreen`** (`crates/gwe-app/src/ui_app.rs`) — legacy XML-экран: `load(root, screen, lang, w, h)`
  → `UiResources` + реальные размеры DDS в `TextureCatalog::dds_sizes` → `UiDocument::parse_file`
  → `layout` → `draw_list` → декодирование DDS-батчей (BC1..BC5, `MAX_TEXTURE_DIM = 4096`,
  отсутствующие → одна белая 1×1) → `UiFrame` → `attach(renderer)`;
  `ensure_size(renderer)` пересобирает экран при изменении размера цели;
  `UiStats` и `report_lines()` (строка статистики в лог).
- **`LuaUiApp`** (`crates/gwe-app/src/ui_lua_app.rs`) — Lua-экран в UI-пассе:
  `load` / `load_with_gameplay` (открывает `LuaApi`, `FontBook` из `<gamedata>/fonts`,
  грузит `scripts/<module>/main.lua` из VFS), `frame(dt, renderer)`:
  `LuaUi::advance(dt)` → `screen.draw(viewport, 1.0, shaper)` → `collect_draw` →
  `append_overlays` → `set_ui_textures` (только если изменился атлас или число
  текстурных слотов) → `set_ui_frame`. Кэш кадра по `FrameKey { stamp, builds, width,
  height, hud_rev, dialog_rev, overlay_rev }` (`ui_lua_app.rs:56-67`), результат
  `FrameOutcome::{Cached, Rebuilt}`, счётчики `LuaUiStats` (29 полей, `ui_lua_app.rs:71-107`).
  `GWE_UI_RECTS=1` — отладочный лог прямоугольников именованных узлов (`ui_lua_app.rs:614-637`).
- **Overlay-only проход**: `LuaUiApp::load_overlay_only(...)` (`ui_lua_app.rs:326-403`) —
  пасс без Lua-экрана: в кадре только прикреплённые оверлеи. Используется для
  `--dialog` без `--ui-lua` и создаётся лениво при первом Backquote/F10/F3, если
  `--ui-lua` не задан (`main.rs:2805-2817`, `3074-3096`, `4518-4530`, `4613-4625`).
- **Порядок наложения в одном кадре** (`append_overlays`, `ui_lua_app.rs:1098-1146`):
  Lua-экран → HUD → диалог → консоль → статистика. Индексы и диапазоны сдвигаются на
  текущие размеры буферов, картинки делят один `texture_index` (сплошные квады
  переиспользуют `__white`), текст ссылается на общий атлас `TextShaper`.
- **Текстуры экранов `gwe-ui`**: `__white` и `gamedata/textures/<name>.dds|.png`
  (декодирование и кэш по имени, `ui_lua_app.rs:1378-1420`); страницы атласа
  добавляются после экранных, текст-батчи ссылаются на `screen_texture_count + atlas_page`.
- **`OverlayPanels`** (`crates/gwe-app/src/overlays_ui.rs`): отдельные `UiTree` +
  `LayoutEngine` + `UiDrawList` для панели консоли/лог-окна и для оверлея статистики;
  `sync_console` / `sync_stats` возвращают `true` при смене вывода (влияет на
  `FrameKey::overlay_rev`), `sync_console_closed` очищает панель, `feed_stats`,
  `set_stats_mode`, `revision()`. Закрытая консоль и выключенный оверлей — ноль узлов,
  нулевые вершины, ревизия не растёт.

---

## 2. Экраны и виджеты

### 2.1 Виды узлов (`NodeKind`) — 15

`crates/gwe-ui/src/tree.rs:192-218`; данные виджетов — `crates/gwe-ui/src/widgets.rs`,
форм-полей — `crates/gwe-ui/src/fields.rs`.

| `NodeKind` | Данные | Построитель `UiTree` | Lua-построитель |
|---|---|---|---|
| `View` | — (контейнер, flex/grid) | `view` | `v:view(props, fn)` |
| `Text(String)` | `NodeProps` текста | `text` | `v:text(props)` / `v:text("строка", props)` |
| `Image(ImageData)` | `texture`, `texture_size`, `nine_slice[4]`, `tint` | `image` | `v:image(props)` |
| `Button(String)` | подпись | `button` | `v:button(props)` / `v:button("Start", props)` |
| `Spacer` | — | `spacer` | `v:spacer(props)` |
| `Scroll(ScrollData)` | `offset`, `offset_x`, `scrollbar`, `horizontal`, `dragging`, `drag_grab`, `drag_start_offset` | `scroll` | `v:scroll(props, fn)` |
| `VirtualList(VirtualListData)` | `items`, `row_height`, `offset`, `selected`, `overscan`, `hover`, `font_size` | `virtual_list` | `v:virtual_list(props)` |
| `Slider(SliderData)` | `min`, `max`, `value`, `step`, `dragging` | `slider` | `v:slider(props)` |
| `Checkbox(CheckboxData)` | `label`, `checked` | `checkbox` | `v:checkbox(props)` |
| `Tabs(TabsData)` | `tabs`, `active`, `tab_height` (32 dp), `hover` | `tabs` | `v:tabs(props)` |
| `Modal(ModalData)` | `open`, `backdrop` (чёрный 60 %), `animated`, `close_on_backdrop` | `modal` | `v:modal(props, fn)` |
| `Tooltip(TooltipData)` | `text`, `visible`, `delay`, `hover_time` | `tooltip` | `v:tooltip(props)` |
| `EditBox(EditBoxData)` | `text`, `placeholder`, `cursor`, `max_chars`, `allowed`, `blink_period`, `blink_t` | `edit_box` | — (Lua-мост: отдельная волна) |
| `ComboBox(ComboBoxData)` | `items`, `selected`, `open`, `row_height`, `max_visible_rows`, `first_row`, `hover`, `font_size` | `combo_box` | — |
| `ProgressBar(ProgressBarData)` | `min`, `max`, `value`, `thickness`, `label`, `fill` | `progress_bar` | — |

`Modal` и `Tooltip` — overlay-виды: рисуются вторым проходом и не участвуют в обычном
обходе (`NodeKind::is_overlay`).

`EditBox`, `ComboBox`, `ProgressBar` — форм-поля для портирования `ui_*`
(план 50 §5.3): данные и события в `crates/gwe-ui/src/fields.rs`, подробности —
§2.3.

`UiTree` — публичные методы (неполный, но полный по построителям и рантайм-сеттерам):
`new(theme)`, `root()`, `theme()`, `set_theme`, `revision`, `visual_revision`,
`mark_dirty`, `dirty_nodes`, `is_dirty`, `clear_dirty`, все построители выше, `set_state`,
`set_state_style`, `set_style`, `set_when`, `set_flex`, `set_text`, `set_runs`, `runs`,
`set_value`, `slider_value`, `set_checked`, `is_checked`, `set_enabled`, `set_visible`,
`set_list_items`, `set_list_len`, `list_selected`, `set_offset`, `set_offset_x`,
`scroll_offset`, `scroll_offset_x`, `scroll_by`, `set_tabs_active`, `tabs_active`,
`set_modal_open`, `modal_stack`, `has_open_modal`, `modal_open`, `set_tooltip_visible`,
`tooltip_visible`, `set_clip_children`, `hovered`, `pressed`, `focused`, `actions`,
`take_actions`, `set_focus`, `top_modal`, `handle_event`, `advance`, `hit_test`,
`focus_next`, `focus_first`, `focus_order`.

Форм-поля (§2.3): `edit_box`, `combo_box`, `progress_bar`, `set_edit_text`,
`edit_text`, `edit_cursor`, `set_edit_cursor`, `edit_insert`, `set_combo_items`,
`set_combo_selected`, `combo_selected`, `combo_selected_text`, `set_combo_open`,
`combo_open`, `set_progress`, `progress`, `widget_events`, `take_widget_events`.

`NodeProps` (`tree.rs:232-442`) — общие свойства: размеры (`width/height/min_*/max_*/size`),
flex (`row/column/gap/wrap_flex/align_items/justify_content/grow/shrink/grid`),
отступы (`padding*`), фон/бордер/радиус, шрифт (`font_family/font_size/font_weight`),
текст (`text_color/text_align/text_wrap/ellipsis/max_lines`), `anchor`, `when`,
`when_style`, `focusable`, `pointer_events`, `visible`, `clip_children`,
`texture_size`, `nine_slice`, `tint`, `style` (inline-`StyleOverride`).
Перечисления: `FlexDirection::{Row, Column}`, `Display::{Flex, Grid}`,
`AlignItems::{Stretch, Start, Center, End}`,
`JustifyContent::{Start, Center, End, SpaceBetween}`,
`AnchorH::{Left, Right, Center, Stretch}`, `AnchorV::{Top, Bottom, Center, Stretch}`,
хелперы `Anchor::{top_left, top_right, bottom_left, bottom_right, center, with_offset}`.

Шрифт по умолчанию темы — `DroidSans` (семейство должно быть в `FontBook`, иначе текст
не отрисуется).

### 2.2 Ввод, hit-test, фокус, модальность

`crates/gwe-ui/src/widgets.rs` — контракт с приложением (`gwe-ui` не зависит от
`gwe-platform`; `gwe-app` переводит ввод платформы в `UiEvent`):
- `PointerButton::{Left, Right, Middle}`.
- `UiKey::{Tab, BackTab, Enter, Escape, Up, Down, Left, Right, Space}` (`BackTab` —
  это Shift+Tab, отдельного поля модификатора нет).
- `UiEvent::{PointerMove{x,y}, PointerDown{button}, PointerUp{button}, Wheel{delta_y},
  Key{key, pressed}, Text(TextInput), FocusLost}`; `Wheel::delta_y` в `dp`,
  положительное значение прокручивает вниз. `Text` несёт `TextInput` (`fields.rs`:
  `Insert(char)`, `Backspace`, `Delete`, `Left`, `Right`, `Home`, `End`, `Clear`) —
  текстовый ввод и клавиши без варианта в `UiKey`; расширять `UiKey`/`UiAction`
  нельзя — их матчат исчерпывающе `gwe-app` и `gwe-lua-api`.
- `UiAction::{Click(NodeId), ValueChanged(NodeId, f32), Checked(NodeId, bool),
  TabChanged(NodeId, u32), Scrolled(NodeId), FocusChanged(Option<NodeId>),
  RowClicked(NodeId, u32), Dismiss(NodeId)}` — забираются через `take_actions()`.
- `UiWidgetEvent::{EditText{node, text}, EditSubmit{node, text}, EditCancel{node},
  ComboChanged{node, index}, ComboOpen{node, open}}` (`fields.rs`) — события с
  payload'ом, не влезающим в `UiAction`; очередь `widget_events()` /
  `take_widget_events()`, `UiWidgetEvent::node()` — id узла.

Семантика `UiTree::handle_event` (`tree.rs`, план 54 UI1): возвращает
`UiEventResult { consumed, actions, widget_events }` — счётчики поставленных в
очередь действий/событий виджетов и **явный признак `consumed`**, который дерево
выводит из собственного состояния ввода (hit-test, фокус, стек модалок), а не из
числа слушателей или успеха Lua-колбэка. Пока `consumed == true`, хост не имеет
права проваливаться в игровой ввод, менять захват курсора или выполнять выход.
- `PointerMove` — обновляет hover, тянет ползунок слайдера и скроллбар;
  `consumed` — указатель над интерактивным виджетом (или его предком).
- `hit_test` (`tree.rs:2495-2533`): самый глубокий видимый узел с `pointer_events` и
  не `Disabled`; более поздние соседи выше; пока открыта модалка, попадания получает
  только её поддерево (клик по подложке возвращает саму модалку; при
  `close_on_backdrop` — `UiAction::Dismiss`). Дети, вылезшие за `clip_children`/`Scroll`,
  не получают попаданий, т.к. точка обязана быть внутри rect предка. У открытого
  `ComboBox` попап ниже коробки считается частью узла (`combo_popup_contains`).
- `PointerDown`/`PointerUp` — пара «нажатие → отпускание» закрепляется за одним
  получателем (`pressed`); отпускание доставляется тому же узлу, даже если
  указатель ушёл с него, и остаётся `consumed` (клик при этом не срабатывает).
  `consumed` есть только у интерактивных виджетов (`Button`, `Checkbox`, `Slider`,
  `Scroll`, `Tabs`, `VirtualList`, `EditBox`, `ComboBox`, `Modal` и их потомки);
  нажатие на обычный контейнер (`View`/`Text`/`Image`/`ProgressBar`) — «пустой клик»
  для хоста.
- `Wheel` — прокрутка `Scroll`/`VirtualList`/открытого `ComboBox` (`consumed` — если
  цель под указателем приняла колесо).
- Клавиши (`on_key`): `Tab`/`BackTab` — переход фокуса по focusable-узлам
  с зацикливанием; `Enter`/`Space` — активация фокуса (`Button` → `Click`,
  `Checkbox` → `Checked`, `VirtualList` → `RowClicked` по выделенной строке,
  `EditBox` → `EditSubmit` по `Enter`, `ComboBox` → открыть/закрыть попап);
  `Escape` — закрыть попап `ComboBox`, `EditCancel` для `EditBox`, иначе
  `Dismiss(top_modal)`; стрелки — слайдер/список/табы/каретка `EditBox`/выбор
  `ComboBox` (`on_arrow`), иначе перевод фокуса. `consumed` — клавишу обработал
  виджет/фокус/модалка; `Escape` без фокуса-виджета и без модалки — `consumed ==
  false` (это явный путь выхода хоста).
- `Text(TextInput)` — применяется к сфокусированному `EditBox`; `consumed` — пока
  фокус на включённом `EditBox` (даже если команда ничего не изменила).
- `FocusLost` — сброс hover/pressed/focus с `FocusChanged(None)`; `consumed` — если
  было что сбрасывать.
- `UiTree::focus_holds_capture()` — `true`, если фокус на `EditBox`/`ComboBox` или
  открыт попап `ComboBox` (временная мера UI1: окно держит курсор у UI и не
  возвращает игровой захват).
- `advance(dt)` (`tree.rs:2403-2490`): плавное появление hover/pressed/focus
  (константа `FADE_SECS = 0.12`), затухание подложки `Modal` при `animated`, задержка
  показа `Tooltip` по наведению на родителя, мигание каретки `EditBox`; раскладку не
  инвалидирует, поднимает только `visual_revision`.

Прокрутка: `ScrollData` + геометрия скроллбара (`tree.rs:1636-1718`), полоса тянется
указателем (`drag_grab`/`drag_start_offset`), колесо двигает `offset`/`offset_x`.

### 2.3 Форм-поля: `EditBox`, `ComboBox`, `ProgressBar`

Добавлены для портирования `ui_*` (план 50 §5.3: `InitEditBox` 8, `InitComboBox` 13,
`InitProgressBar` 3). Данные — `crates/gwe-ui/src/fields.rs`, построители и сеттеры —
`crates/gwe-ui/src/tree.rs`, отрисовка — `draw.rs` (`emit_edit_box`, `emit_combo_box`,
`emit_progress_bar`), дефолтные стили — `Theme::resolve_with` (`style.rs`), внутренние
размеры — `measure_leaf` (`layout.rs`).

| `NodeKind` | Данные (`fields.rs`) | Построитель `UiTree` | Focusable | События |
|---|---|---|---|---|
| `EditBox(EditBoxData)` | `text`, `placeholder`, `cursor` (байт), `max_chars`, `allowed`, `blink_period`, `blink_t` | `edit_box` | да | `UiWidgetEvent::EditText` / `EditSubmit` / `EditCancel` |
| `ComboBox(ComboBoxData)` | `items`, `selected`, `open`, `row_height` (28 dp), `max_visible_rows` (8), `first_row`, `hover`, `font_size` (14 dp) | `combo_box` | да | `UiWidgetEvent::ComboChanged` / `ComboOpen` |
| `ProgressBar(ProgressBarData)` | `min`, `max`, `value`, `thickness` (8 dp), `label`, `fill` | `progress_bar` | нет | — |

Рантайм-сеттеры/геттеры (`tree.rs`): `set_edit_text`/`edit_text`,
`set_edit_cursor`/`edit_cursor`, `edit_insert`, `set_combo_items`,
`set_combo_selected`/`combo_selected`/`combo_selected_text`,
`set_combo_open`/`combo_open`, `set_progress`/`progress`,
`widget_events`/`take_widget_events`. Данные на узле:
`UiNode::{edit_box, combo_box, progress_bar}`.

**Конвенции.** Значения — `min..=max`, как у `SliderData` (у `ProgressBarData` есть
`from_fraction`, `from_percent`, `fraction()`, `percent()`); `cursor` — байтовое
смещение по границе UTF-8 (как в `ConsoleUiState`); `row_height` у `ComboBox` —
полная высота коробки и строки попапа (рамка вычитается в `measure_leaf`); все
размеры в `dp`.

**`EditBox`.** Однострочный ввод: `UiEvent::Text(TextInput::{Insert(char),
Backspace, Delete, Left, Right, Home, End, Clear})` применяется к сфокусированному
узлу (фильтр `allowed`, лимит `max_chars`, `Disabled` — игнор). `UiKey::Left/Right`
двигают каретку (фокус остаётся), `Up/Down` уходят в обход фокуса, `Enter` —
`EditSubmit`, `Escape` — `EditCancel`, `Space` сам по себе ничего не вставляет
(пробел приходит как `Insert(' ')`). Клик по полю фокусирует его и ставит каретку в
конец; потеря фокуса сбрасывает фазу мигания. Каретка мигает в `advance(dt)`
(`blink_period`, по умолчанию 1 с, `0` — не мигает) и перерисовывается без
инвалидации раскладки (только `visual_revision`). Вставка строкой (paste) —
`UiTree::edit_insert` (эмитит `EditText`), программная установка — `set_edit_text`
(событий не эмитит). Стиль по умолчанию: фон `surface` (`disabled_bg`), рамка
`border` 1 dp (`focus_ring` 2 dp в фокусе), `radius_small`, padding `8×4 dp`, шрифт
`font_size_body`, текст `text` (`disabled_text`); пустое поле рисует `placeholder`
цветом `text_muted`. Авто-ширина — максимум из ширин текста и плейсхолдера + 2 dp
под каретку; когда каретка выходит за контент, текст сдвигается по горизонтали.

**`ComboBox`.** Закрытая коробка: выбранный пункт (`selected_text`) и шеврон (три
полосы) справа. Клик по коробке (или `Enter`/`Space` в фокусе) открывает попап
ниже коробки; клик по строке попапа выбирает её и закрывает; клик вне, `Escape`
или повторный клик по коробке — закрывает; `Up/Down` в фокусе меняют `selected`
(в том числе в закрытом состоянии) и держат фокус. Окно попапа — `max_visible_rows`
строк (`0` = все), `first_row` следует за выбранным (`ensure_visible`); колесо мыши
над открытым попапом листает по одной строке. Попап рисует сам узел в своём
z-порядке и клипует по собственному прямоугольнику; `hit_test` считает попап
частью узла (`combo_popup_contains`). Стиль: фон `surface_alt`, рамка
`border`/`focus_ring`, `radius_small`, padding `8×0 dp`; строки попапа — фон
`surface`, выбранная `primary_pressed`, hover `surface_alt`, текст
`text`/`background`/`disabled_text`.

**`ProgressBar`.** Только отрисовка: дорожка `surface_alt` (`disabled_bg` при
`Disabled`) и заливка `fill.unwrap_or(primary)` шириной `rect.w * fraction()`;
скругление — `radius` стиля, ограниченный половиной высоты; `label` (если задан)
рисуется по центру шрифтом `font_size_small`. Высота при авто-высоте —
`thickness` dp. Фокуса и событий нет; значение меняет `set_progress` (клампится в
`min..=max`, нечисловое значение игнорируется).

Пример (Rust):

```rust
let edit = tree.edit_box(panel, EditBoxData::new("").placeholder("Name").max_chars(16), NodeProps::new());
let combo = tree.combo_box(panel, ComboBoxData::new(vec!["Low".into(), "High".into()], Some(0)), NodeProps::new());
let bar = tree.progress_bar(panel, ProgressBarData::from_percent(40.0).label("40%"), NodeProps::new().width(Dimension::dp(200.0)));
tree.handle_event(UiEvent::Text(TextInput::Insert('A')), &layout); // только при фокусе на edit
tree.handle_event(UiEvent::Key { key: UiKey::Enter, pressed: true }, &layout);
for ev in tree.take_widget_events() { /* on_change / on_submit / on_select */ }
tree.set_progress(bar, 75.0);
```

Для будущего Lua-моста: имена видов — `edit_box`, `combo_box`, `progress_bar` (как
`WidgetKind::name` в `registry.rs`), колбэки — `on_change` (текст или индекс),
`on_submit`, `on_cancel`, `on_select` / `on_open`.

---

## 3. Оверлеи и экраны в приложении

### 3.1 Консоль и окно лога

- Виджеты: `crates/gwe-ui/src/console.rs` (`ConsoleUiState`, `build_console`),
  `crates/gwe-ui/src/log_window.rs` (`LogWindowState`, `build_log_window`).
- Приложение: `crates/gwe-app/src/console_app.rs` (`ConsoleApp`), хост команд —
  `console_host.rs` (`AppConsoleHost`), подсказки — `console_suggest.rs`, кольцо лога
  `log_capture.rs`.
- Клавиши (`console_app.rs:641-885`): `Backquote` / `F10` — открыть/закрыть консоль
  команд; `Shift+Backquote` — читаемое окно лога (взаимоисключающе с консолью);
  `Escape` — закрыть; `Tab` — дополнение; `Up/Down` — история (пустая строка/режим
  истории) либо навигация по списку подсказок (когда набран текст); `PageUp/PageDown` —
  прокрутка (10 строк, `CONSOLE_PAGE_LINES`; для лог-окна `LOG_WINDOW_PAGE_LINES = 10`);
  `Home/End` — в лог-окне к началу/концу; `Ctrl+C`/`Ctrl+V` — внутренний буфер обмена;
  колесо — `WHEEL_LINES_PER_NOTCH = 3.0` строк на щелчок; `Enter`/`NumpadEnter` — выполнить.
- `ConsoleUiState` (`console.rs:255-300`, `594-729`): буфер + курсор (байтовый индекс),
  история (`CONSOLE_HISTORY_LIMIT = 100`), черновик, прокрутка лога, попап подсказок
  (`CONSOLE_MAX_COMPLETIONS = 8`); `handle_input(ConsoleInput) -> ConsoleOutcome`
  (`Ignored | Changed | Submit(String) | Close`). Правила Up/Down/Tab/Enter описаны в
  шапке `console.rs:19-40`.
- Метрики: `ConsoleMetrics::from_font_scale(con_font_scale)` — `font_size = 14*scale`,
  `row_height = 18*scale`, `header 20*scale`, `input 26*scale`, `hint 18*scale`,
  `padding 10*scale`, `gap 4*scale`; масштаб санитизируется в
  `MIN_CONSOLE_FONT_SCALE = 0.6 .. MAX_CONSOLE_FONT_SCALE = 2.5`.
  `ConsoleModel::panel_height()` = `command_chrome() + rows*row_height + попап`.
- Высота панели: `con_height` — доля высоты вьюпорта, дефолт `CONSOLE_HEIGHT_FRACTION = 0.4`,
  код зажимает в `MIN_CONSOLE_HEIGHT = 0.1 .. MAX_CONSOLE_HEIGHT = 0.9`
  (`console_app.rs:64-69, 236-247`); число строк =
  `((viewport_h * fraction / scale) - chrome) / row_height`, зажимается в `3..64`
  (`console_app.rs:997-1013`).
- CVars (`crates/gwe-core/src/cvars.rs:682-684`): `con_open` (bool, 0), `con_height`
  (float 0.4, домен 0.15..0.9), `con_font_scale` (float 1.0, домен 0.5..3.0).
  `--console` → `con_open=1` (`cvars_app.rs:651`). Изменения `con_open/con_height/con_font_scale`
  классифицируются как `ChangeKind::Console` (`cvars_runtime.rs:82`) и пересобирают панель
  (ключ `sync_console` включает ревизию, вьюпорт, `font_scale`, `height_fraction`).
- Модель: `ConsoleModel { title, lines, rows, input, cursor, completions,
  completion_index, hints, font_scale }`; заголовок `"GWE console"`, подсказка по
  умолчанию `DEFAULT_CONSOLE_HINTS = "TAB complete  UP/DOWN history|suggestions  PGUP/PGDN
  scroll  ENTER run  ESC close"`, иначе — контекстная строка `hint_line()`.
- Лог-окно: `LogWindowModel { title, lines, rows, hints, font_scale }`, заголовок
  `LOG_WINDOW_TITLE = "Log"`, `LogLineKind::{Error, Warn, Info, Debug, Trace}` с цветами и
  метками `ERROR/WARN/INFO/DEBUG/TRACE`; строки берутся из `log_capture` (кольцо
  `LOG_RING_CAPACITY`, лимит `LOG_WINDOW_MAX_LINES`), подсказка
  `"<N> line(s)  PGUP/PGDN wheel scroll  ESC close"`; текст, вводимый с клавиатуры,
  лог-окно проглатывает.
- Ввод, не потреблённый консолью, уходит дальше; при открытии консоли курсор
  освобождается, геймплейный ввод ставится на паузу (`main.rs:2819-2826`).
- Команды и внешние обработчики (`stats`, `profile`, `cam`, `weather`, `time`, `clouds`,
  `water`, `net`, `cutaway`, `lua <code>`) — см. `docs/console.md` и
  `console_host.rs:1-28`.

### 3.2 Оверлей статистики

- Виджет: `crates/gwe-ui/src/stats_overlay.rs` (`StatsOverlay`, `build_stats_overlay`,
  `OverlayMode`, `FrameSample`, `fps_color`, `window_stats`).
- Режимы `OverlayMode::{Off, Compact, Detailed, Full}`; `parse` принимает
  `off|0`, `compact|1`, `detailed|detail|2`, `full|3` (без учёта регистра, с trim);
  `as_str()`, `is_on()`, `next()` (цикл Off → Compact → Detailed → Full → Off).
- CVar `r_showfps` (`Int 0..3`, дефолт `0` — выключен, флаг `archive`; `crates/gwe-core/src/cvars.rs:704`), `--showfps <mode|0..3>` — алиас
  (`cvars_app.rs:144-170, 651-656`), `F3` — цикл режимов (`main.rs:3071-3096`),
  команда консоли `stats <mode>` пишет `r_showfps`.
- Что рисует: `Compact` — одна сводная строка; `Detailed` — сводка + CPU / процесс /
  VRAM / sim / scene / hitches; `Full` — `Detailed` + таблица GPU-пассов (сортировка по
  убыванию) + спарклайн времени кадра. Пустые/неизвестные значения опускаются
  (`GPU n/a`, нет строки `VRAM`, если аллокатор не отдал данные, `gpu passes n/a`).
- Форматы строк (по коду):
  `FPS {:.0} | frame {:.1} ms (p99 {:.1}, max {:.1}) | GPU ... | draws N | frame #N`,
  `CPU {:.2} ms (enc ..., sub ..., other ...)`,
  `proc RAM N MB (priv ..., peak ...) | heap ... | proc CPU N% / N thr`,
  `VRAM A / B MB (tex ..., geom ..., blocks N)`,
  `sim tick ... ms, ... Hz, sim/real ..., agents ..., npcs ...`,
  `vis V/T, batches ..., draws ... (ui ...), tris ..., details ..., views ...`,
  `hitches 16.7ms: N | 33ms: N`, `gpu passes (N)` + строки `  <pass> <ms> ms`,
  `frame ms ▁▂▃… max X` (8 символов `SPARK_BLOCKS`).
- `FrameSample` — 33 поля (`stats_overlay.rs:128-196`): `frame_index`, `frame_ms`,
  `cpu_ms`, `encode_ms`, `submit_ms`, `gpu_ms`, `present_ms`, `draw_calls`,
  `ui_draw_calls`, `views`, `passes: [(&'static str, f32); MAX_GPU_PASSES]`,
  `pass_count`, `sim_tick_ms`, `sim_ticks_per_s`, `sim_ratio`, `sim_agents`,
  `npcs_rendered`, `visible_visuals`, `total_visuals`, `batches`, `triangles`,
  `details_instances`, `process_rss_mb`, `process_private_mb`, `process_peak_mb`,
  `process_cpu_pct`, `threads`, `gpu_alloc_mb`, `gpu_alloc_blocks`, `gpu_budget_mb`,
  `textures_mb`, `geometry_mb`, `heap_mb`. Ноль = «неизвестно/не измерено».
  `push_pass` игнорирует записи сверх `MAX_GPU_PASSES = 16`.
- Константы: `STATS_RING_LEN = 240`, `STATS_SPARK_LEN = 60`,
  `STATS_TEXT_REFRESH_SECS = 0.25` (текст переформатируется не чаще 4 Гц),
  `STATS_EMA_TAU_SECS = 0.25`, `HITCH_16_MS = 16.7`, `HITCH_33_MS = 33.0`,
  `STATS_OVERLAY_MARGIN = 16`, `STATS_OVERLAY_PADDING = 8`, `STATS_OVERLAY_GAP = 2`,
  `STATS_OVERLAY_ROW_HEIGHT = 18`, `STATS_OVERLAY_FONT_SIZE = 14`.
  `fps_color`: `>= 55` зелёный, `>= 28` жёлтый, ниже — красный, нечисло — muted.
- Панель: верхний левый угол со смещением 16 dp, `max_width` = ширина вьюпорта минус два
  отступа (строки обрезаются с `…`), `clip_children(true)`, `pointer_events(false)`,
  без радиуса (MODE_SOLID). При `Off` `build_stats_overlay` возвращает `None` — ноль
  узлов и нулевая работа.
- Источник данных: `crates/gwe-app/src/stats_app.rs` — `StatsSampler::sample(...)`
  заполняет `FrameSample` из `FrameReport`, `Renderer::last_gpu_passes`,
  `Renderer::tracked_memory_mb`, `Device::allocator_report`, `SimSnapshot`,
  `SceneSnapshot`, `OsStats`; `StatsSummary { sample, fps }` в общем `Rc<Cell<..>>`
  читает консольная команда `stats` (`report_lines`).

### 3.3 HUD и инвентарь

- Виджеты (`crates/gwe-ui/src/hud.rs`): `build_hud(tree, parent, &HudModel)` (панель
  витальных показателей: полосы HP/стамины с цветом по доле
  `hp_color` — зелёный > 50 %, жёлтый > 25 %, иначе красный; текст; панель патронов;
  деньги; прицел; вспышка урона; всплывающие события; строка подсказок клавиш) и
  `build_inventory(tree, parent, &InventoryModel)` (центральная панель 640×440 dp,
  radius 8, заголовок с кошельком, виртуализированный список строк, детальная строка
  выбранного, вес, статус, кнопки `Use`/`Close`, подсказки).
- Константы: `HUD_MARGIN = 24`, `MAX_POPUPS = 4`, `INVENTORY_ROW_HEIGHT = 28`; весь
  текст HUD/инвентаря — один размер 14 dp (одна страница атласа на пиксельный размер).
- Модели: `HudModel { hp, max_hp, stamina, max_stamina, ammo, max_ammo, money,
  damage_flash, popups, hints, crosshair }`, `HudNodes`, `InventoryRow`, `InventoryModel
  { title, rows, selected, offset, money, total_weight, max_weight, status, hints }`,
  `InventoryNodes`, `HintItem { key, label }`, `InventoryNav::{step, edge}`,
  `format_money` (пробелы каждые 3 разряда), `format_weight`, `kind_tag`.
- Приложение (`crates/gwe-app/src/hud_app.rs`, `HudApp`): читает живые
  `SharedActor`/`SharedInventory`/`SharedItems`/`SharedEquipment`; взаимодействие
  (`--play`): `Tab`/`I` — открыть/закрыть инвентарь, `Up/Down` — выбор строки,
  `Enter`/`Space` — использовать (`item`-предметы лечат +10 HP, `USE_HEAL = 10.0`,
  прочие сообщаются как выбранные), `Escape` — закрыть, указатель — hover/клик/кнопки/
  прокрутка (сам HUD ввод не перехватывает). Всплывающие события живут `POPUP_TTL = 2.5` с.
  Лимит веса в шапке — `gwe_items::BASE_MAX_WEIGHT` (50 кг) + бонус экипировки.
- Флаги: `--ui-hud` (прикрепить HUD+инвентарь к UI-пассу; требует `--ui-lua`),
  `--hud-inventory` (старт с открытым инвентарём; требует `--ui-hud`) — `main.rs:784-785,
  1197-1203`.
- Клавиши `Tab`/`I` приходят в HUD из `main.rs:3144-3181` (через `UiKey::Tab`; HUD и
  диалог «съедают» нажатие раньше Lua-экрана и геймплейного ввода).

### 3.4 Диалоги

- Виджет (`crates/gwe-ui/src/dialog.rs`): `build_dialog(tree, parent, &DialogModel)`;
  `DIALOG_ROW_HEIGHT = 28`, `DIALOG_PANEL_WIDTH = 820`, `DIALOG_PANEL_HEIGHT = 560`,
  `DIALOG_PHRASE_HEIGHT = 120`, маркер `LOCKED_MARK = "[locked]"`; типы `DialogReplyRow`
  (index, phrase, text, key, available, reason, is_final, is_dummy), `DialogModel`,
  `DialogNav`, `DialogNodes`.
- Приложение (`crates/gwe-app/src/dialog_app.rs`, `DialogApp`): панель на движке
  `gwe-dialogs` через `SharedDialogs`; `Up/Down` — выбор ответа, `Enter`/`Space` — сказать
  выбранное (или сообщить причину блокировки), `Escape` — закрыть, указатель — hover /
  клик / кнопки. Тексты — реальные строки GW: `<text>` — ключ локализации, разрешается
  через `StringTable` с fallback на сырое значение; пробелы схлопываются (`collapse_ws`).
  Счётчики `DialogAppStats` (rebuilds, redraws, rows, selected, locked_selections, errors, …).
- Флаги: `--dialog <id>` (открыть диалог; без `--ui-lua` UI-пасс работает в
  overlay-only режиме), `--dialog-profile <id>` (дополнительно проверить, предлагается ли
  диалог профилю NPC; требует `--dialog`) — `main.rs:126-133, 786-787, 1203-1204`.
- Тот же движок виден из Lua как `gwe.dialogs.*` (`docs/lua_api.md`).

### 3.5 Legacy X-Ray XML UI (`--ui`)

- Флаги: `--ui <screen>` (например `gw_main_tiles`, `maingame_16`, `ui_mm_opt`),
  `--ui-lang rus|eng` (дефолт `rus`), `main.rs:411-412, 773-781`. `--ui` и `--ui-lua`
  нельзя комбинировать (`main.rs:1192`).
- Крейт `gwe-ui-xray`:
  - `xml.rs` — лояльный парсер X-Ray XML (фрагменты, несколько корней, `#include`,
    комментарии, CDATA, сущности, UTF-8/CP1251).
  - `layout.rs` — `UiDocument::layout(&resources, w, h)` на базе `1024×768`
    (`UI_BASE_WIDTH/HEIGHT`), масштабирует по `w/1024`, `h/768`; якоря `r`/`b`;
    поддерживаются `texture` / `texture_*` и текст `text`; цветные теги `%c[...]`
    (`color_defs.xml`, `%c[a,r,g,b]`); локализация через `StringTable`.
  - `fonts.rs` — `configs/fonts.ltx`, размеры как в X-Ray
    (`px = size * (h/900) * size_scale * aspect_scale * text_scale`, `DEFAULT_TEXT_SCALE = 0.85`).
  - `textures.rs` — `configs/ui/textures_descr/*.xml`, `configs/ui/color_defs.xml`,
    `dds_sizes`; `strings.rs` — `configs/text/<lang>`.
  - `atlas.rs` — глифовый атлас `ATLAS_PAGE_SIZE = 1024` (ab_glyph).
  - **Неподдерживаемые контейнеры** (`layout.rs:586-604`): `list`, `listbox`, `list_box`,
    `scroll`, `scroll_view`, `scroll_bar`, `track_bar`, `edit`, `editbox`, `edit_box`,
    `combo_box`, `tab`, `table`, `dragdrop_list` — рендерятся только фоновая текстура и
    стиль текста, в остальном — предупреждение
    `unsupported node <tag>: only background texture and text style are rendered`.
  - Ввода/интерактива в крейте нет вообще (ни `UiEvent`, ни hit-test).
- Экран ищется как `<gamedata>/configs/ui/<screen>.xml` (или `<screen>` без `.xml`),
  иначе ошибка `screen '<name>' not found (tried ...)` (`ui_app.rs:422-445`).
  В дереве `GlobalWar/gamedata/configs/ui` сейчас 170 XML-файлов (проверено локально);
  `gw_main_tiles.xml`, `maingame_16.xml`, `ui_mm_opt.xml` на месте.
- Тестом (`ui_app.rs:551-569`, путь данных `D:\Games\GlobalWarRust`) проверяется сборка
  и валидация кадра для `gw_main_tiles` в 1280×720; без каталога данных тесты сами
  пропускаются.

### 3.6 Lua UI (`--ui-lua`)

- Запуск: `--ui-lua <module>` → `<root>/gamedata/scripts/<module>/main.lua`;
  `--ui-screen <name>` — какой экран показывать (по умолчанию имя модуля);
  `--ui-screen`/`--ui-hud` требуют `--ui-lua` (`main.rs:415, 1194-1199`).
  Пример модуля — `samples/mods/ui_demo/main.lua` (view/text/button, `tabs`,
  `slider` + `checkbox`, `virtual_list` на 1000 строк, `scroll`, `tooltip`, `modal`).
- При запуске приложение проверяет экран до подключения обработчиков и публикации
  изменений состояния. Ошибка в модуле или отсутствие экрана отменяют изменения.
  Подробнее о [регистрации и лимитах Lua](lua_api.md#ограничения-gweui).
- С `--play --ui-hud` пассивный экран оставляет управление игроку. Меню с
  доступными для фокуса элементами сохраняет курсор даже при включённом HUD.
  Условия захвата описаны в [input.md](input.md).
- Модель (`crates/gwe-lua-api/src/ui/mod.rs:1-52`): экран — именованный `UiTree`,
  собранный скриптом; дерево пересобирается только при выполнении скрипта (загрузка
  модуля, hot-reload, явный `gwe.ui.screen`), но не каждый кадр. Узлы имеют стабильный
  `id`/`name`; реестр `name -> NodeId` на экран; рантайм-сеттеры идут по имени.
- Lua-API (prelude `crates/gwe-lua-api/src/ui/prelude.rs`, нативы `natives.rs`,
  парсер свойств `props.rs`):
  - `gwe.ui.screen(name, fn)` / `gwe.ui.screen(name, {layer=...})` — транзакционная
    сборка с откатом при ошибке; `screen:build(fn)`, `screen:view(props, fn)`.
  - Построители (12): `v:view/text/button/image/spacer/scroll/virtual_list/slider/
    checkbox/tabs/modal/tooltip`; функции в props не передаются — колбэки остаются в
    Lua-таблице `gwe.ui._callbacks[screen][node][prop]`.
  - Колбэки (6): `on_click(screen, id)`, `on_change(screen, id, value)`,
    `on_checked(screen, id, checked)` (fallback на `on_change`),
    `on_tab(screen, id, index)`, `on_select(screen, id, row)`,
    `on_dismiss(screen, id)`; ручная регистрация `gwe.ui.on(screen, id, kind, fn)` и
    `screen:on_*`; ошибка колбэка ловится, логируется
    (в логе `gwe.ui callback 'prop' failed`) и считается в `UiStats::callback_errors`.
  - Хелперы экрана (`Screen:set_text/set_runs/set_value/set_checked/set_enabled/
    set_visible/set_list_items/set_list_len/set_offset/set_offset_x/set_tabs_active/
    set_modal_open/set_tooltip_visible` и парные `get_*`, `screen:unload()`), в нативах —
    `gwe.ui.set_text`, `set_runs`, `set_value`, `set_checked`, `set_enabled`,
    `set_visible`, `set_list_items`, `set_list_len`, `set_offset`, `set_offset_x`,
    `set_tabs_active`, `set_modal_open`, `set_tooltip_visible`, `get_text`, `get_value`,
    `get_checked`, `get_enabled`, `get_visible`, `get_offset`, `get_offset_x`,
    `get_tabs_active`, `get_modal_open`, `get_tooltip_visible`; служебные
    `_node_add`, `_screen_begin/_abort/_commit`, `_apply_theme`, `_remove_screen`,
    `_dispatch`, `_rollback_callbacks`, `_forget_callbacks`, `_run_source`, `advance`.
  - Темы: `gwe.ui.theme(tokens)`, `gwe.ui.theme(name, tokens)`,
    `gwe.ui.set_theme(name_or_tokens)` — патч `Tokens` применяется ко всем живым экранам.
  - `gwe.ui.unload(name)`.
  - Цвета в props: `"#RRGGBB"`, `"#RRGGBBAA"`, `"#RGB"` или `{r,g,b,a?}` (0..1);
    размеры: число = `dp`, либо `"50%"`, `"100vw"`, `"50vh"`, `"12dp"`, `"auto"`
    (`props.rs:9-14`).
- Локализация: `gwe.loc(id)` из таблицы строк `gamedata/configs/text/<lang>` (язык —
  `LuaApiConfig::lang`, для `--ui-lua` берётся из `--ui-lang`); литеральные строки в
  `text`-props разрешены.
- Hot-reload: `LuaUi::reload_screen(name)` перечитывает исходник из VFS, выполняет и
  откатывает дерево/имена/колбэки при ошибке; `LuaApi::reload_module_vfs` снимает
  снапшот экранов, чтобы провал перезагрузки модуля не ломал UI.
- Кадр: `LuaUi::access(name)` → `UiScreenRef::{layout, draw}` (кэшированный
  `LayoutEngine` и `UiDrawList`); в горячем пути Lua не вызывается.
- Ввод в Lua-экран (`main.rs`, `crates/gwe-app/src/ui_router.rs`, план 54 UI1):
  один порядок слоёв на событие — системные экраны и консоль (меню сохранений,
  консоль, HUD/диалог) → активная модалка и попап экрана → фокус экрана → ввод
  игрока / захват курсора / явный выход. Клавиши карты действий
  (`input.ui_key_edges()` → `UiEvent::Key`) и кнопки указателя
  (`PointerDown/PointerUp`) проходят через `WindowInputRouter`, который кормит
  экран (`LuaUiApp::send_event`) и читает явный `UiActionResult::consumed`
  (`UiEventResult::consumed` дерева; не зависит от наличия Lua-слушателя и успеха
  колбэка). Поглощённое экраном событие не выходит из приложения, не меняет
  захват курсора и не доходит до игрока: `Escape` в сфокусированном `EditBox`
  (`EditCancel`), в открытом `ComboBox` (`ComboOpen(false)`) или по модалке
  (`Dismiss`) не завершает приложение; `Enter` в поле/на кнопке не входит в игру;
  пара «нажатие → отпускание» закреплена за одним получателем, поэтому отпускание
  после клика по полю не возобновляет игру. Явный выход — `Escape`, который никто
  не забрал (нет фокуса-виджета и модалки), работает как раньше. В `--play` вход в
  игру по-прежнему даёт `Enter` без фокуса или клик по кнопке/пустому месту, но
  только если модалка не открыта и `LuaUiApp::focus_holds_capture()` == `false`
  (временная мера: пока фокус у `EditBox`/`ComboBox` или открыт попап, курсор
  остаётся у UI, `should_restore_capture` не возвращает захват).

---

### 3.7 Меню сохранений (`--save-menu` / `savemenu`, план 44D)

- **Модель/панель** `gwe-ui::save_menu` (`SaveMenuModel`, `SaveSlotRow`,
  `SaveMenuNodes`, `build_save_menu`): панель 860×600 dp по центру,
  заголовок «SAVES (N)», виртуальный список слотов (26 dp строка, markers
  `[quick]`/`[auto]`/`[invalid]`), блок превью/метаданных (150 dp, перенос),
  строка статуса, кнопки Save/Load/Delete/Close, подсказки клавиш; шрифт
  14 dp (общий атлас глифов UI-паса). В подтверждении удаления кнопки
  переименовываются (`Confirm`/`Cancel`), превью показывает предупреждение.
- **Хост** `gwe-app/src/save_menu_app.rs::SaveMenuApp`: открытие/закрытие,
  построение строк из `save_app::SlotView` (`list_save_views`: метаданные
  контейнера + секция `Preview`), выбор, активация (Load / Save новой
  строки), подтверждение удаления, обработка `UiKey` (Up/Down/Enter/Space/
  Escape/Tab/BackTab) и `UiEvent` (PointerMove/Down/Up/Wheel, клик вне
  панели). Возвращает `SaveMenuAction` (Save/Load/Delete/Refresh) — хост
  `gwe-app/src/save_ui.rs` выполняет действие через `save_app` и обновляет
  список.
- **UI-пас**: `LuaUiApp` (`ui_lua_app.rs`) владеет `save_menu` (как HUD и
  диалог), синкает его каждый кадр, включает ревизию в `FrameKey` и
  добавляет draw-лист после HUD/диалога и до панели консоли/статистики.
  Закрытая панель — пустой draw-лист (0 узлов, кэш кадра не сбрасывается).
- **Ввод** (`main.rs`, окно): пока панель открыта, она модальна — все
  клавиши/кнопки/колесо идут в неё (F3/F5/F9/игра не видят), захват курсора
  отпущен и игра на паузе; при закрытии захват восстанавливается
  (`should_restore_capture`). `--save-menu` в headless печатает `disabled`;
  при отсутствии `--ui-lua`/`--console`/`--dialog` окно создаёт overlay-only
  Lua-пас (как для консоли/F3).

## 4. Карта файлов и ключевые типы

| Файл | Что внутри |
|---|---|
| `crates/gwe-ui/src/lib.rs` | реэкспорты ядра, шапка пайплайна |
| `crates/gwe-ui/src/tree.rs` | `NodeId`, `NodeKind`, `NodeProps`, `FlexProps`, `Anchor*`, `When`, `ImageData`, `UiNode`, `UiTree` (построители, сеттеры, `handle_event`, `advance`, `hit_test`, фокус) |
| `crates/gwe-ui/src/widgets.rs` | `PointerButton`, `UiKey`, `UiEvent`, `UiAction`, `ScrollData`, `VirtualListData(+Metrics)`, `SliderData`, `CheckboxData`, `TabsData`, `ModalData`, `TooltipData` |
| `crates/gwe-ui/src/fields.rs` | `TextInput`, `UiWidgetEvent`, `EditBoxData`, `ComboBoxData`, `ProgressBarData` (форм-поля, §2.3) |
| `crates/gwe-ui/src/style.rs` | `Color`, `EdgeInsets`, `Border`, `TextStyle`, `Style`, `StyleOverride`, `State`, `Tokens`, `Theme`, `ResolvedStyle` |
| `crates/gwe-ui/src/units.rs` | `Dimension`, `UiScale`, `Rect` |
| `crates/gwe-ui/src/layout.rs` | `UiLayout`, `LayoutEngine`, `when_matches`, `resolved_style` |
| `crates/gwe-ui/src/text.rs` | `FontBook`, `TextShaper`, `TextRun`, `ShapeRequest`, `ShapedText/Line/Glyph`, `AtlasInfo/Page/PageUpdate`, `GlyphInfo` |
| `crates/gwe-ui/src/draw.rs` | `UiDrawList`, `UiVertex`, `TextureBatch`, `TextBatch`, `ClipRange`, `MODE_*`, `emit_nine_slice_quads` |
| `crates/gwe-ui/src/console.rs` | `ConsoleUiState`, `ConsoleInput/Outcome`, `ConsoleModel/Nodes/Metrics/Line/Kind`, `ConsoleLineKind`, `Suggestion`, `build_console` |
| `crates/gwe-ui/src/log_window.rs` | `LogWindowState/Line/Model/Nodes`, `LogLineKind`, `build_log_window` |
| `crates/gwe-ui/src/stats_overlay.rs` | `StatsOverlay`, `OverlayMode`, `FrameSample`, `WindowStats`, `StatsLineKind`, `fps_color`, `build_stats_overlay` |
| `crates/gwe-ui/src/hud.rs` | `HudModel/Nodes`, `InventoryModel/Row/Nodes`, `HintItem`, `InventoryNav`, `build_hud`, `build_inventory` |
| `crates/gwe-ui/src/dialog.rs` | `DialogModel/Nav/Nodes/ReplyRow`, `build_dialog` |
| `crates/gwe-ui/src/save_menu.rs` | `SaveMenuModel/SlotRow/Nodes`, `build_save_menu` (меню сохранений 44D) |
| `crates/gwe-ui/src/bin/ui_core_bench.rs` | бенч ядра (~200 узлов, 4 разрешения, счётчик аллокаций) |
| `crates/gwe-ui-xray/src/*.rs` | `xml`, `layout`, `fonts`, `textures`, `strings`, `atlas`, `draw`, `ltx`, `encoding`, `bin/ui_bench.rs` |
| `crates/gwe-render/src/ui.rs` | `UiVertex`, `UiBatch`, `UiClip`, `UiFrame`, `UiDrawCmd`, `validate` |
| `shaders/gwe/ui.wgsl` | вершинный/фрагментный шейдер UI-пасса, SDF скругление |
| `crates/gwe-lua-api/src/ui/mod.rs` | `LuaUi`, `UiRegistry`, `UiScreenRef`, `UiScreenInfo`, `UiStats`, hot-reload |
| `crates/gwe-lua-api/src/ui/prelude.rs` | Lua-prelude: построители, `screen`, колбэки, темы |
| `crates/gwe-lua-api/src/ui/natives.rs` | нативные `gwe.ui.*` |
| `crates/gwe-lua-api/src/ui/props.rs` | парсинг props и токенов темы |
| `crates/gwe-app/src/ui_app.rs` | `UiScreen` (legacy XML), `UiStats`, декод DDS |
| `crates/gwe-app/src/ui_lua_app.rs` | `LuaUiApp`, `LuaUiStats`, `FrameKey/Outcome`, `append_overlays` |
| `crates/gwe-app/src/overlays_ui.rs` | `OverlayPanels` (консоль + статистика) |
| `crates/gwe-app/src/console_app.rs`, `console_host.rs`, `console_suggest.rs`, `log_capture.rs` | консоль, хост команд, подсказки, кольцо лога |
| `crates/gwe-app/src/stats_app.rs` | `StatsSampler`, `FrameSample` → сводка для консоли |
| `crates/gwe-app/src/hud_app.rs` | `HudApp` (+инвентарь) |
| `crates/gwe-app/src/dialog_app.rs` | `DialogApp` |
| `crates/gwe-app/src/save_menu_app.rs` | `SaveMenuApp` (панель сохранений 44D, действия Save/Load/Delete/Refresh) |
| `crates/gwe-app/src/save_ui.rs` | окно: маршрутизация ввода в панель сохранений, F5/F9, автосейв |
| `crates/gwe-app/src/main.rs` | CLI-флаги, ввод → `UiEvent`, ленивый overlay-only пасс |

### Как добавить виджет

1. `crates/gwe-ui/src/widgets.rs` — POD-структура данных (`*Data`), если нужна.
2. `crates/gwe-ui/src/tree.rs` — вариант `NodeKind`, построитель в `UiTree`, при
   необходимости — сеттеры/геттеры и правки `handle_event`/`hit_test`.
3. `crates/gwe-ui/src/style.rs` — дефолтный стиль по состояниям в `Theme::resolve_with`.
4. `crates/gwe-ui/src/layout.rs` — внутренние размеры/раскладка
   (`build_taffy_style`, измерение текста), если узел не обычный контейнер.
5. `crates/gwe-ui/src/draw.rs` — эмиссия квадов (и `radius` → `MODE_SDF`), клиппинг,
   учёт в `quad_count`.
6. `crates/gwe-ui/src/lib.rs` — реэкспорт.
7. `crates/gwe-lua-api/src/ui/`: `prelude.rs` (построитель + колбэки в `CALLBACK_PROPS`),
   `props.rs` (разбор свойств), `natives.rs` (сеттеры/геттеры), при необходимости
   `mod.rs` (действие → колбэк).
8. Тесты: `crates/gwe-ui/tests/*` (и `crates/gwe-lua-api/tests/ui_lua.rs` для Lua-слоя);
   документация — этот файл и (после появления раздела) `docs/lua_api.md`.

### Как добавить экран/оверлей в приложение

1. Виджет-экран в `gwe-ui`: модуль `crates/gwe-ui/src/<экран>.rs` с `build_<экран>` +
   POD-модель (образцы: `hud.rs`, `dialog.rs`, `console.rs`, `stats_overlay.rs`),
   реэкспорт в `lib.rs`.
2. Хост в `gwe-app`: структура `<Экран>App` с `UiTree` + `LayoutEngine` + `UiDrawList`
   (образцы: `hud_app.rs`, `dialog_app.rs`, `overlays_ui.rs`), кэш по ревизии/вьюпорту.
3. Прикрепление в `LuaUiApp` (поле + `enable_*`, ревизия в `FrameKey`) и вывод в
   `append_overlays` в нужном порядке наложения (`ui_lua_app.rs:1098-1146`).
4. Флаг в `cfg`/`parse`/help и валидация в `main.rs` (+ тест `parse(...)`).
5. Ввод: `send_*_key` / `send_*_event` и вызовы из обработчиков `main.rs`.

---

## 5. Тесты и проверка

- `cargo test -p gwe-ui`: **105** тестов — 88 интеграционных
  (`tests/console_ui.rs` 12, `gwe_ui_core.rs` 9, `gwe_ui_event_consumed.rs` 9 —
  `consumed`/пара нажатие-отпускание/`focus_holds_capture` (план 54 UI1),
  `gwe_ui_form_fields.rs` 6, `gwe_ui_hud.rs` 5, `gwe_ui_polish.rs` 8,
  `gwe_ui_save_menu.rs` 4, `gwe_ui_widgets.rs` 9, `stats_overlay.rs` 26) и 17
  внутри крейта (`dialog.rs` 3, `hud.rs` 4, `registry.rs` 5, `save_menu.rs` 3,
  `units.rs` 2).
  Контрольный шрифт — `crates/gwe-ui/tests/fixtures/DroidSans.ttf` (190 044 байта).
- `cargo test -p gwe-ui-xray`: **17** — `tests/gwe_ui.rs` 15 + `encoding.rs` 2.
- `cargo test -p gwe-lua-api`: `tests/ui_lua.rs` **14** (сборка дерева/раскладки на
  двух разрешениях, клик и колбэк, слайдер/чекбокс/табы + сеттеры, virtual_list/
  modal/tooltip, hot-reload с откатом, откат экрана при перезагрузке модуля, темы из Lua,
  ошибка колбэка), `tests/ui_consumed_lua.rs` 6 (`consumed` с Lua-обработчиками, без
  них и с падающим колбэком; `focus_holds_capture`), `tests/loc.rs` 3.
- `gwe-app`: внутри крейта 31 UI-тест (`hud_app.rs` 8, `dialog_app.rs` 7,
  `ui_lua_app.rs` 5, `overlays_ui.rs` 3, `items_app.rs` 4, `ui_app.rs` 3,
  `console_host.rs` 1) + `tests/console_app_tests.rs` 16,
  `tests/log_capture_tests.rs` 4, `tests/ui_router_tests.rs` 14 (маршрутизатор окна
  `src/ui_router.rs` с реальным Lua-экраном: `--play` и без, с обработчиками и без);
  `main.rs` содержит 28 тестов (разбор CLI-флагов и т.п.).
- Бенчи: `cargo run -p gwe-ui --bin ui_core_bench` (сцена ~200 узлов, 1280×720 /
  1920×1080 / 2560×1080 / 3840×2160, подсчёт аллокаций); `cargo run -p gwe-ui-xray --bin ui_bench`
  (разбор всех UI XML из `D:\Games\GlobalWarRust`, опционально пишет `w6_ui_atlas.png`
  и `w6_ui_layout.json`).
- Стенда `GlobalWar/utils/ui_sim` в этом репозитории **нет** (`tools/` содержит только
  `w20_baseline.py`); проверка Lua-экрана по координатам — только через
  `GWE_UI_RECTS=1` (лог `rect <name> x y w h`) и тесты.
- Тесты `ui_app.rs` и часть `ui_lua_app.rs` требуют игровых данных по пути
  `D:\Games\GlobalWarRust` и сами пропускаются (`eprintln!("skip: ...")`), если каталога
  нет.

---

## 6. Ограничения (проверено по коду)

- **Нет системного буфера обмена в консоли.** `ConsoleHost::clipboard` /
  `set_clipboard` имеют пустые дефолты (`crates/gwe-app/src/console_commands.rs:99-110`);
  `AppConsoleHost` их не переопределяет — `console_host.rs:27-28`: «the console pastes its
  own internal buffer; there is no OS clipboard integration yet». `Ctrl+C`/`Ctrl+V`
  работают только с внутренним буфером `ConsoleUiState`.
- **Нет бюджета видеопамяти/памяти для UI.** Ограничения — только
  `MAX_TEXTURE_DIM = 4096` на одно изображение (`ui_app.rs:36`) и клампы консоли
  (3..64 строки). Число атлас-страниц и экранных текстур не ограничено. В оверлее
  статистики `gpu_budget_mb` приходит из аллокатора wgpu и на wgpu 31 равен `None`
  (строка `VRAM` тогда показывает только занятый объём — `stats_app.rs:13-14`).
- **Пользовательского масштаба UI нет.** `user_scale` всегда `1.0` в `gwe-app`;
  множитель `0.75..=2.0` поддержан только в `gwe-ui`/`gwe-lua-api` и покрыт тестами
  ядра; cvar'а для масштаба UI нет.
- **Текст HUD-хрома не локализован.** Строки `ИНВЕНТАРЬ`, `Выберите предмет`,
  `Инвентарь пуст` и подсказки — жёстко зашитые русские константы
  (`hud_app.rs:47-57`); `InventoryModel::default().title = "INVENTORY"` в `gwe-ui`.
  Названия предметов и попапы приходят из строковой таблицы игры.
- **Lua UI не проверяет, что текст берётся только из loc.** `gwe.loc(id)` — штатный
  способ, но `text`-props принимают и литеральные строки; валидации «только loc» нет.
- **Legacy XML UI (`--ui`) статичен.** Никакого ввода, фокуса и hit-test в
  `gwe-ui-xray` нет; раскладка жёсткая от базы 1024×768; списки/скроллы/edit/tab/table/
  combo/dragdrop_list не рендерятся (только фон + текст, с предупреждением); склейка
  `--ui` + `--ui-lua` запрещена; `--ui-hud`/`--ui-screen`/`--dialog-profile` требуют
  своих базовых флагов.
- **Клиппинг только прямоугольный.** Скруглённый scissor не моделируется
  (`draw.rs:26-28`): радиус применяется к самому кваду через `MODE_SDF`.
- **`gwe.ui.*` не описан в `docs/lua_api.md`.** В файле всего 4 упоминания (все про
  `gwe.loc` в разделе `gwe.dialogs`); фактическая документация слоя — шапка
  `crates/gwe-lua-api/src/ui/mod.rs:1-52`, `prelude.rs:1-29` и `props.rs:1-14`.
- **Оверлеи требуют окна и UI-пасса.** В headless-режиме UI не рисуется; пасс для
  консоли/статистики создаётся лениво при первом `Backquote`/`F10`/`F3`, и его
  неудачная инициализация пишется предупреждением в лог (`UI pass not started: ...`).
- **Цвета/отступы темы зашиты в коде** (`Tokens::default`); файла темы/конфига с
  пользовательскими значениями нет — менять токены можно только из Lua
  (`gwe.ui.theme`) на живой сессии.
- **`EditBox` — только однострочный, без выделения и буфера обмена.** Нет
  `selection`, `Ctrl+A/C/V/X`, перетаскивания мышью и постановки каретки кликом
  (клик фокусирует поле и ставит каретку в конец текста). Вставка — по символу
  через `UiEvent::Text(TextInput::Insert(ch))` либо строкой через
  `UiTree::edit_insert` (путь paste). Смещение каретки считается по ширине
  префикса строки; двунаправленный текст/RTL не поддерживается.
- **`ComboBox`: попап живёт в z-порядке узла и в прямоугольниках предков.**
  Список рисует сам узел ниже коробки (`ComboBoxData::popup_rect`), это не
  дочерний узел: клик по строке попапа ловится, только если точка внутри rect'ов
  всех предков (`hit_rec`), и попап не переворачивается вверх у нижней границы
  экрана. Колесо мыши двигает окно на одну строку за событие (величина
  `delta_y` не учитывается). Одновременно открыт только один combo: открытие
  другого, клик вне или потеря фокуса закрывают предыдущий.
- **`ProgressBar` — только горизонтальный.** Вертикальной ориентации, градиентов
  и сегментов нет; `label` рисуется по центру поверх полосы, форматирование
  процентов — на стороне вызывающего (`fraction()`/`percent()`).
- **Форм-поля (`EditBox`/`ComboBox`/`ProgressBar`) ещё не подключены к `gwe.ui`
  (Lua) и `gwe-app`.** В `gwe-lua-api/src/ui/natives.rs` (разбор `kind`) и
  `mod.rs` (действие → колбэк) новых видов нет; `UiWidgetEvent` требует дренажа
  `take_widget_events()` в Lua-мосте. `UiKey`/`UiAction` намеренно не
  расширялись (их матчат исчерпывающе `gwe-app` и `gwe-lua-api`), поэтому
  текстовый ввод идёт через `UiEvent::Text(TextInput)`.
- **Ввод с клавиатуры в `EditBox` (план 54 UI2, ещё не сделано).** Текст с
  платформы в экран окна не доставляется: `UiEvent::Text(TextInput)` приходит только
  из тестов/инструментов, поэтому в `--play --ui-lua` набор в сфокусированное поле
  пока не работает. Пока фокус на `EditBox`/`ComboBox`, `Escape` всегда трактуется
  как `EditCancel`/закрытие списка (выйти из приложения можно, сняв фокус кликом по
  другому виджету или закрыв модалку), а `focus_holds_capture()` временно удерживает
  курсор у UI: клик по полю/списку не возобновляет игру.
