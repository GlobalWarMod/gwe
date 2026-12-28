# 42. Внешние шейдеры (файлы в ресурсах игры) и кэш компиляции

> **Статус на 28.12.2026 — Реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Внешние WGSL, include/if, синхронизация, кеши SPIR-V и PSO проверяются тестами холодного и повторного запуска.
>
> **Границы реализации**
>
> Горячая перезагрузка была опциональной. Сброс доступен через `--shader-cache-clear`. Консольная команда из эскиза отсутствует.
>
> Проверено по [`render/shader_files.rs:316`](../crates/gwe-render/src/shader_files.rs#L316).

**Исходный статус:** запрошено владельцем (2026-12-24): «шейдеры не должны лежать в исходниках движка — как в xray:
все шейдеры в папке shaders в ресурсах запускаемой игры + кэш, чтобы не перекомпилировать всё при каждом старте».
Делать после того, как агент облаков (`8bb5696e`) закроет `gwe-render` (он добавит `clouds.rs` с WGSL —
их тоже вынести в файлы).

## 1. Где лежат шейдеры

Сейчас весь WGSL — Rust-строки в `crates/gwe-render/src/{shaders.rs, water.rs, clouds.rs}` (+ `sky.rs`,
`ui.rs`, `environment.rs` как строители строк). Переносим в отдельные файлы `.wgsl`:

- **Канонические файлы в репозитории:** `gwe/shaders/gwe/*.wgsl` (шлются с движком; в git — обычный текст,
  диффы и ревью шейдеров идут как код).
- **Рабочие файлы в ресурсах игры:** `<root>/gamedata/shaders/gwe/*.wgsl` — здесь их читает движок и сюда их
  правят моды/разработчики (наш рабочий корень `D:\Games\GlobalWarRust` менять можно свободно).
- **Порядок поиска:** `--shader-dir <dir>` → `<root>/gamedata/shaders/gwe/` → каталог `shaders/gwe` рядом с
  exe → `gwe/shaders/gwe` из репозитория (`CARGO_MANIFEST_DIR/../../shaders/gwe`, для тестов/разработки) →
  понятная ошибка с именем файла. Если в `<root>/gamedata/shaders/gwe/` файла нет — движок кладёт туда
  каноническую копию при старте (`--sync-shaders`, по умолчанию включено), чтобы шейдеры были видны и
  редактируемы в ресурсах игры; существующие файлы не перезаписываются (приоритет у ресурсов игры).
- Имя файла = имя шейдера без префиксов: `world.wgsl`, `world_gbuffer.wgsl`, `scene.wgsl`, `scene_gbuffer.wgsl`,
  `skinned.wgsl`, `skinned_batch.wgsl`, `skinned_gbuffer.wgsl`, `skinned_batch_gbuffer.wgsl`, `shadow.wgsl`,
  `shadow_skinned.wgsl`, `shadow_skinned_batch.wgsl`, `lighting.wgsl`, `sky.wgsl`, `water_xray.wgsl`,
  `water_high.wgsl`, `water_depth_copy.wgsl`, `rain.wgsl`, `ui.wgsl`, `quad.wgsl`, `tonemap_quad.wgsl`,
  `clouds_common.wgsl`, `cloud_sky.wgsl`, `cloud_shadow.wgsl`, `env.wgsl` (общий блок `EnvironmentUniform` и
  тонмап-функции), `tonemap_finish.wgsl` (HDR/legacy варианты `finish_color`).
- **HLSL X-Ray (`gamedata/shaders/r3|gl|shared`) движок по-прежнему не читает** — это шейдеры xray-16.

## 2. Шаблонизация (минимальный препроцессор)

В шейдерах есть шаблонные вставки (HDR/legacy варианты `finish_color`, `env`, `sky_sampling` и т.п.).
В файлах — директивы, разворачиваемые загрузчиком в Rust:

- `#include "env.wgsl"` — вставка другого файла (рекурсивно, с защитой от циклов и лимитом глубины);
- `#if hdr` / `#if !hdr` / `#else` / `#endif` — вариант HDR vs legacy (флаг `hdr` из `Renderer`);
- `#define NAME` + `NAME`? — не нужно; хватит include + if;
- `//` комментарии разрешены, `#` в начале строки — только директивы (в WGSL нет `#`).

Rust-API `shaders.rs` сохраняет сигнатуры (`world_wgsl()`, `water_high_wgsl(hdr)`, …) — они становятся
обёртками над загрузчиком (`ShaderFiles::load("world.wgsl", flags)`), чтобы не ломать тесты и вызовы.

## 3. Кэш компиляции (не компилировать всё при каждом старте)

Двухуровневый, в `<root>/appdata/shaders_cache/gwe/`:

1. **SPIR-V-кэш (naga):** при первом запуске каждый шейдер парсится и валидируется `naga`, конвертируется в
   SPIR-V (`naga::back::spv`) и кладётся в `shaders_cache/gwe/<name>-<hash>.spv` (+ `.json` с метаданными:
   хеш препроцессированного WGSL, версия naga/wgpu, флаги). На старте — если хеш совпал, читаем `.spv` и
   отдаём в wgpu без повторного парсинга WGSL (проверить, какой путь принимает wgpu 31 на Vulkan:
   `ShaderSource::SpirV` / `create_shader_module_passthrough` за фичей `spirv`/`PASSTHROUGH_SHADERS`; если
   `create_shader_module` с SPIR-V недоступен без фичи — включить фичу wgpu; если и это не выйдет,
   зафиксировать замером, что naga-парсинг быстрый, и оставить только п.2, написав это в отчёте).
   Битый/устаревший/несовпадающий кэш — молча удаляется и пересобирается.
2. **Vulkan PipelineCache (wgpu `PipelineCache`, `Features::PIPELINE_CACHE`):** бинарный блоб
   `pipeline_cache.bin` (создаётся через `create_pipeline_cache` с данными прошлого запуска, передаётся во
   все `create_*_pipeline`, сохраняется `get_data()` при выходе/раз в N секунд) — драйвер не компилирует
   PSO заново каждый старт. Если фича недоступна/блоб не принят — работать без неё (debug-лог).
3. **Препроцессированный WGSL-текст** кэшировать не обязательно (чтение файлов быстрое), но метрику
   загрузки замерить отдельно: чтение+препроцесс, naga-parse+validate, создание `ShaderModule`,
   создание пайплайнов.

**Флаги:** `--shader-cache on|off` (дефолт on), `--shader-cache-clear` (очистить каталог кэша и выйти/стартовать
с пересборкой), `--shader-dir <path>`, `--sync-shaders`/`--no-sync-shaders`, `--reload-shaders` (по желанию —
горячая перезагрузка по нажатию/команде консоли). Всё это потом ляжет в CVars (`r_shader_cache`,
`r_shader_dir`, `r_sync_shaders`).

## 4. Приёмка

- `cargo test --workspace` зелёный; naga-валидация всех шейдеров идёт через файлы (тесты находят
  канонические шейдеры в репозитории без игрового корня).
- Новые тесты: разворачивание `#include`/`#if hdr` (и ошибки: цикл, отсутствующая директива, `#endif` без
  `#if`), порядок поиска (game root > exe > repo), синк канонических файлов в `<root>/gamedata/shaders/gwe`
  (существующие файлы не затираются), кэш roundtrip: первый запуск пишет кэш, второй читает (метка в логе
  «cached N/N»), изменение файла шейдера → хеш меняется → пересборка только его, битый кэш → пересборка.
- Реальный прогон (release, `--root D:\Games\GlobalWarRust`, `--level factory`):
  - время старта до первого кадра и суммарное время загрузки шейдеров: холодный кэш vs тёплый (реальный
    замер в мс, до/после);
  - `--shader-cache-clear` → пересоздание; подменить шейдер в `<root>/gamedata/shaders/gwe/world.wgsl`
    (например, изменить цвет) → картинка меняется без пересборки движка;
  - кадр с тёплым кэшем бит-в-бит совпадает с кадром без кэша (frame-metrics diff = 0);
  - FPS `--play --frames 240 --no-vsync` без падения; `--profile metrics` GPU-пассы без изменений.
- Документация (русский): новый раздел `docs/render.md` «Шейдеры: файлы, препроцессор, кэш»,
  `docs/changelog.md` («Добавлено»), при появлении флагов — строка в README/доке флагов.

## 5. Очередь

1. Дождаться закрытия облаков (`8bb5696e`) — их WGSL тоже переезжает в файлы (`clouds_common/cloud_sky/cloud_shadow`).
2. Фиксер: вынос всех WGSL в `gwe/shaders/gwe/`, загрузчик + препроцессор + синк в `<root>/gamedata/shaders/gwe/`,
   кэш (SPIR-V + PipelineCache), флаги, тесты, замеры старта, документация.
3. CVars (`plans/40`) заводят `r_shader_cache`/`r_shader_dir`/`r_sync_shaders`; консоль — `shaders reload|cache clear`.
4. Размер файлов: шейдеры — отдельные `.wgsl`; Rust-обвязка — новый небольшой модуль `shader_files.rs` (≤500 строк),
   `shaders.rs` только уменьшается (становится тоньше, при желании позже разбить по семействам).
