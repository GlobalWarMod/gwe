# Wave 14B note → waves 15/16: incremental UI atlas upload (gwe-render / gwe-rhi)

> **Статус на 28.12.2026 — Частично реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> CPU отдаёт изменившиеся страницы через `dirty_page_updates_since`. Поведение покрыто тестами.
>
> **Осталось**
>
> `LuaUiApp` всё ещё вызывает `set_ui_textures` для всего набора. Обновлять существующую страницу и добавлять новую без пересоздания остальных.
>
> Проверено по [`ui/text.rs:672`](../crates/gwe-ui/src/text.rs#L672), [`app/ui_lua_app.rs:837`](../crates/gwe-app/src/ui_lua_app.rs#L837).

Состояние на конец волны 14B (агент 14B; `gwe-render/**`, `gwe-rhi/**` не трогались):

## Что уже есть (CPU / `gwe-ui` / `gwe-app`)

- `gwe_ui::TextShaper` (аддитивно, волна 14B):
  - `atlas_revision()`, `atlas_page_revision(page)`, `atlas_page_revisions()`;
  - `dirty_pages_since(rev) -> Vec<u32>` (страницы с `page_revision > rev`);
  - `page_pixels(page) -> Option<&[u8]>` — RGBA8 всей страницы;
  - `page_pixels_since(page, rev) -> Option<&[u8]>` — пиксели только если страница изменилась после `rev`;
  - `dirty_page_updates_since(rev) -> Vec<AtlasPageUpdate<'_>>` — zero-copy список
    `{ page, width, height, revision, pixels }` изменившихся страниц (пустой, если атлас не менялся).
  - тесты: `gwe-ui/tests/gwe_ui_polish.rs::incremental_atlas_dirty_pages_and_json_like_info`,
    `::dirty_page_updates_and_page_pixels_since`.
- `gwe-lua-api`: `UiScreenRef::named_rects()` (диагностика/автотесты раскладки),
  `LuaUi::atlas_info` / `atlas_dirty_pages` (реэкспорт `TextShaper`).

## Что осталось (рендер)

`crates/gwe-app/src/ui_lua_app.rs::LuaUiApp::update` до сих пор перезаливает атлас **целиком**:
при любом изменении `TextShaper::atlas_revision()` все страницы заново копируются в
`WorldTexture::rgba8` и вызывается `Renderer::set_ui_textures(screen_textures + все страницы атласа)` —
`set_ui_textures` пересоздаёт **все** GPU-текстуры и bind groups.

Нужно в `gwe-render` (и при необходимости `gwe-rhi` / `gwe-rhi-wgpu`):

1. **`gwe-rhi`**: обновление уже созданной текстуры без пересоздания —
   `Device::write_texture(texture: &Texture, region: TextureWrite { x, y, width, height, bytes_per_row, data })`
   (в wgpu это `queue.write_texture` в `Texture`-ресурс, сохраняемый в `TextureResource`).
   Сейчас у `Device` только `create_texture` / `create_texture_with_data` / `create_texture_with_mips`.
2. **`gwe-render`**: аддитивный API инкрементального обновления UI-текстур, например
   `Renderer::update_ui_atlas_pages(&mut self, updates: &[UiTextureUpdate])`,
   где `UiTextureUpdate { index: u32, width: u32, height: u32, pixels: Vec<u8> / &[u8] }`:
   - `index` — тот же индекс в списке `set_ui_textures` (`screen_texture_count + page`);
   - если текстура с этим `index` уже есть и совпадает по размеру — `write_texture` только её региона;
   - если `index == len` — создать новую страницу (append bind group), не трогая остальные;
   - текущий `UiFrame` не сбрасывать (в отличие от `set_ui_textures`, который обнуляет
     `self.ui.frame`, если индексов стало меньше).
3. **`gwe-app/src/ui_lua_app.rs`** (наш файл): заменить блок `need_atlas` на
   `let updates = self.shaper.dirty_page_updates_since(self.uploaded_atlas_rev.unwrap_or(0));`
   и при непустом списке звать `renderer.update_ui_atlas_pages(...)` (страницы, ушедшие вперёд
   по индексу, — новые). `uploaded_atlas_rev = self.shaper.atlas_revision()`.
   Экранные текстуры (`self.textures`) по-прежнему заливаются `set_ui_textures` только при
   изменении их числа/набора (на старте/при появлении новой картинки).

Ожидаемый эффект: при появлении нового глифа передаётся ~4 МБ одной изменённой страницы
вместо всех страниц атласа + не пересоздаются bind groups остальных страниц/экранных текстур.
