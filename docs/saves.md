# Сохранения и снапшоты GWE

Поддерживаются снимки симуляции, сохранения игры в окне, headless и dedicated. Форматы GWE описаны ниже. Старые сохранения X-Ray не поддерживаются (решение D10).

### Смена состояния и окна в [111/1](../plans/111-remaining-work-roadmap.md#acceptance1)

Клиент пишет в `appdata/saves/client/<slot>.gwesave`. Импорт старого источника выбирается отдельно. Текущая секция **Sim v5** хранит исходный запрос числа NPC и занятость слотов. Значения ID и поколения сохраняют смысл при повторном занятии слота. Для старой v4 восстанавливаются локальные контроллеры при совместимом полном составе. Читатель v4 не понимает v5. Версия относится к секции Sim, сетевой протокол прежний.

Повторное создание окна сохраняет симуляцию, VM, роль сети, инвентарь и таймеры. Поверхность освобождается в `Suspended`, новое окно подключается к прежнему устройству. Если изменить формат поверхности без пересоздания рендера нельзя, приложение завершает работу с ошибкой. До первого успешно показанного кадра на новой поверхности новый снимок при выходе запрещён. Ранее принятые фоновые записи завершаются по обычному правилу. Для явных `--sim` и `--play` проверяется присутствие запрошенной службы в момент подготовки каждого снимка.

F9 и загрузка из меню выполняются на границе шага. Хранилище повторно проверяет версию и байты выбранного слота, владелец сверяет эпоху, роль и состояние закрытия. При успехе следующий кадр показывает восстановленное состояние без шага за прежний интервал. Старый ввод, очередь кадровых эффектов и активные источники звука сбрасываются. При ошибке проверки прежнее состояние остаётся действующим. Отдельная загрузка новой карты и произвольная отмена блокирующего нативного вызова сюда не входят.

Для проверки на Windows собрать `cargo build --release -p gwe-app --bin gwe --features gwe-platform-winit/lifecycle-probe`. При `GWE_RECREATE_AT=48` сборка проверки один раз вызывает обработчики приостановки и возобновления и создаёт новое нативное окно после 48 запросов на отрисовку. При дополнительной переменной `GWE_CLOSE_SUSPENDED=1` вместо возобновления в обработчик передаётся закрытие. Запускать с изолированной копией профиля. Обычная сборка эти переменные не читает.

С 44B/44C добавлено **ядро сейвов** (`crates/gwe-save`: контейнер `GWESAVE\0`, слоты,
writer/reader, формат чистых таблиц, секция `Lua`) и **Lua-слой** `gwe.save.*`
(`crates/gwe-lua-api/src/save/`): хуки `on_save`/`on_load`, бинарный writer/reader,
сериализация таблиц, вызов хуков из Rust-хелперов `collect_save_sections` /
`invoke_load_hooks`.

**Волна 44A (2026-12-27)**: единая модель состояния и конвейер сейвов подключены к
приложению `gwe-app` (окно `--play`/`--sim`, `--headless`, `--exec`): секции
`World/Sim`, `Player`, `Actor`, `Inventory`, `Equipment`, `Trade`, `Dialogs`, `Items`,
`HUD`, `Weather/Time`, `Lua`, `LuaMeta`, слоты `appdata/saves/<slot>.gwesave`,
консольные команды `save <slot>` / `load <slot>` / `saves`, CLI `--save <slot>` /
`--load <slot>`, вызов Lua-хуков. Подробно — **§10**. **44D** (UI слотов,
превью-метаданные `Preview`, F5/F9, автосейв) реализован — см. **§11**;
**44E** (серверная часть: dedicated-сервер на `GWESAVE` с игроками/предметами/интентами) реализован — см. **§9**.

## 1. Что есть сейчас

- **Снапшот мира** (`WorldSim::save_snapshot` / `load_snapshot`, `crates/gwe-sim/src/sim_snapshot.rs`,
  реэкспортируется библиотекой `gwe-headless`):
  сохраняет и восстанавливает состояние headless-симуляции мира (агенты, GOAP, навигация,
  ALife, бой, схемы/селекторы) **бит-в-бит** (float пишутся как raw bit patterns) и
  проверяется тестами на детерминизм (snapshot → load → те же тики дают тот же снапшот).
- **CLI `gwe-headless`**: `--save-snapshot <path>` (после `--ticks` или на `--snapshot-tick N`),
  `--load-snapshot <path>` (загрузить после инициализации и продолжить `--ticks`).
- **Выделенный сервер (волна 23A, `docs/net.md` §12)**: `gwe-headless --dedicated --save <file>`
  пишет тот же снапшот `WorldSim` (`GWESNAP\0` v2) при штатном завершении, `--load <file>`
  загружает его до старта прослушивания; в снапшот входят только мир/агенты/ALife/Lua-метаданные,
  без игроков, инвентарей/предметов и состояния Lua VM (см. раздел 9).
- **Контейнер** `gwe_world::snapshot` (`crates/gwe-world/src/snapshot.rs`): magic `GWESNAP\0`,
  `FORMAT_VERSION = 2`, флаги `FLAG_ALIFE`/`FLAG_LUA`, заголовок (tick, hz, число агентов,
  seed (зарезервирован), имя уровня для проверки совместимости, root — информационно),
  таблица секций (≤ `MAX_SECTIONS = 64`), CRC32 (IEEE) в конце; парсер не доверяет длинам из
  файла (все чтения с проверкой границ, строки ≤ 4096 байт, typed `SnapshotError` вместо паник).
- **Меню/консоли сохранения в `gwe.exe` нет** (актуально до 44A; с 44A
  консольные `save <slot>`/`load <slot>`/`saves` и CLI `--save`/`--load`
  подключены — см. §10; UI-меню слотов — 44D). Команда консоли `save` без
  аргумента по-прежнему пишет только архив cvar'ов `appdata/gwe_settings.ltx`,
  а не состояние мира.

Замер (2026-12-25, `gwe-headless --level factory --agents 1000 --combat --alife --ticks 600`,
24 потока ECS): файл **469 309 Б (0.45 МБ)**, encode 1.06 мс + запись 0.49 мс = 1.55 мс;
загрузка: чтение 0.21 мс + restore 4.51 мс = 4.72 мс (tick 601).

## 2. Что входит в снапшот

Заголовок (см. выше): tick, hz, agents, seed (резерв), **имя уровня** (сверяется при
загрузке), root (диагностика), флаги `ALIFE`/`LUA`.

| id | секция | что хранится |
|---|---|---|
| 1 | `Sim` | tick, число агентов, hz, dt, бюджет GOAP-планировщика (планов/тик, мкс, chunk), курсор планировщика; на агента: ECS-компоненты `Position`, `Velocity`, `Goal`, `Agent` (id, hp, max_hp, состояние Idle/Patrol/Combat/Flee), id физического персонажа и полный `CharacterState` (позиция, накопленная вертикальная скорость, `grounded`), `AgentSim` (цель/узел, флаги движения, `stuck/idle` тики, RNG, `goals_reached`, путь узлами и курсор), мозг GOAP (цель, план, курсор шага, dirty, world state, LOD-тир) |
| 2 | `Counters` | счётчики тика (`TickCounters`), тайминги фаз (`PhaseTimes`), `measured_ticks`, `resnapped` |
| 3 | `Nav` | конфигурация навигации: наличие, бюджеты, `floor_tolerance`, picker, `y_offset`, `PathLimits`, `PathOptions` (сам граф `level.ai` не хранится — строится из ассетов уровня) |
| 4 | `Alife` | версия 2: счётчики моста, `alife_rate`, полное офлайн-состояние ALife-мира: конфиг, террейны, отряды, id участников, online-центр, статистика |
| 5 | `Lua` | только факт наличия Lua-моста, имя модуля, бюджет событий на тик и интервал `sim_tick` |
| 6 | `Combat` | версия 2: вкл/выкл боя, оверрайды дальности/урона/порога лечения; на агента — `alive`, команда, цель, LOS-кандидат, тик последнего выстрела, патроны, тик последнего урона, последний атакующий, `action_start_tick`, timed-action, отступление, паника/тик паники, сторона укрытия/тик укрытия; счётчики (выстрелы, попадания, урон, смерти, LOS, отступления, squad alerts, hear, паники, укрытия, тайминги) |
| 7 | `Logic` | рантайм схем/селекторов на агента (схема, секция, `section_tick`, `switches`, anchor, home, курсор патруля, последний hp%, тики последнего урона/услышанного) + счётчики логики |

Проверки при загрузке: при несовпадении имени уровня, числа агентов, tick rate, флагов
ALife/Lua загрузка — ошибка; секции `Combat` v1 читаются, секция `Logic` необязательна
(снапшот без неё сохраняет свежесобранное состояние схем).

## 3. Что НЕ входит

- **Lua VM**: переменные модуля, таймеры, очереди событий, счётчики моста, состояние
  `gwe.logic`/`gwe.ui`/`gwe.dialogs`/предметов. При загрузке модуль открывается заново
  (`scripts/<module>/main.lua`), его переменные и таймеры сбрасываются.
- **Игрок `--play`** (позиция/инвентарь/экипировка/деньги/диалоги/торговля/квесты) — оконное
  приложение и его состояние в снапшот не входят.
- Анимации NPC (клип/фаза), погода/время/облака, UI, динамические тела физики и рэгдоллы
  (в мире только статический тримеш уровня и кинематические капсулы персонажей),
  статические объекты уровня, сам навигационный граф, диагностические события моста ALife
  (`offline_moves`, `arrivals`, `jobs_changed`, `online_entered/left`).
- Сетевые `ObjectId` (u32) — появятся в формате с волной 22 (пока в контейнере только seed и
  id агентов).

## 4. Lua и сохранения

- **Прямого API сохранения из Lua нет**: нет `gwe.save`, `savegame`, `gwe.on_snapshot` /
  `gwe.on_restore`. Планируемая система полноценных сейвов и Lua-хуков описана в
  `plans/44-full-saves-lua-hooks.md` (проект: `gwe.save.on_save(writer)` / `on_load(reader)`,
  побайтовые `w:u8/i8/u16/i16/u32/i32/u64/i64/f32/f64/bool/string/bytes`, `w:table/r:table`
  для чистых таблиц, секция `Lua` с блоками модулей).
- Что Lua **может** сделать так, чтобы его влияние попало в снапшот: изменить состояние,
  которое принадлежит Rust-симуляции и сериализуется — например, отправить команды логики
  (`gwe.logic` → `LogicCommand`), изменить ALife-мир (`gwe.alife`), бой (`--combat`),
  состояние агентов/перемещения. Эти изменения попадут в секции `Sim`/`Alife`/`Combat`/
  `Logic`. Собственные переменные Lua-модуля не сохраняются; при загрузке модуль
  стартует заново и должен сам восстановить нужное из доступного read-only снапшота мира
  (`gwe.entity`, `gwe.alife`, `gwe.logic`), либо применить детерминированную инициализацию.
- Cvar'ы, изменённые из Lua (`gwe.cvars`), сохраняются отдельно — в архив
  `appdata/gwe_settings.ltx` (команда консоли `save`), а не в снапшот мира.

## 5. Ограничения и планы

- Пользовательских слотов сохранения, автосейва, меню «Загрузить/Сохранить» и сейвов
  оконного `gwe.exe` пока нет — это план 44 (`plans/44-full-saves-lua-hooks.md`): этапы
  44A (единая модель `SaveState` всех подсистем, включая игрока/инвентарь/экипировку/
  торговлю/диалоги/время/погоду), 44B (контейнер `GWESAVE`, слоты, команды `save/load/saves`,
  меню), 44C (Lua-хуки `gwe.save.on_save/on_load` + writer/reader + таблицы), 44D (UI слотов
  и автосейв), 44E (ObjectId/сеть/dedicated `--save/--load`).
- Dedicated-сервер (волна 23, plans/25-network-mp.md) сохраняет игру в слот `GWESAVE` (44E, §9)
  и читает legacy-снапшоты `GWESNAP` world-only; формат снапшота версионируется (`FORMAT_VERSION`, версии секций).
- Старые сейвы X-Ray (`.scoc`/`.scop`) не читаются и не пишутся (D10).

## 6. Ядро сейвов (план 44, этапы 44B + хранилище 44C): `crates/gwe-save`

Отдельный крейт без внешних зависимостей (`gwe-save`), общий для приложения и
Lua-слоя. Формат — **`GWESAVE\0` v1** (наследник `GWESNAP\0`; старые снапшоты
`gwe-headless` читаются отдельным путём и не смешиваются с сейвами). Все
целые — little-endian; `string` = `u32` длина + UTF-8; `bytes` = `u32` длина +
сырые байты; `f32`/`f64` пишутся/читаются сырыми битами IEEE-754 (NaN-пейлоад,
±inf, `-0.0` сохраняются бит-точно).

### 6.1. Контейнер (`gwe_save::container`)

| поле | размер | примечание |
|---|---|---|
| magic | 8 | `GWESAVE\0` (`gwe_save::MAGIC`) |
| version | u32 | `FORMAT_VERSION = 1` |
| flags | u32 | зарезервировано, `KNOWN_FLAGS = 0` (ненулевые биты → ошибка) |
| metadata | переменно | `SaveMetadata`: `slot`, `display_name`, `level`, `fingerprint: [u8; 16]`, `tick: u64`, `game_time_ms: u64`, `hours: f64`, `saved_at_ms: u64`, `engine_version` |
| section count | u32 | ≤ `MAX_SECTIONS = 64` |
| section table | `count` записей | `name: string` (≤ 64 Б, без управляющих символов), `version: u32` (версия формата секции), `flags: u32` (`SECTION_FLAG_REQUIRED = 1`), `len: u32`, `offset: u64` (от начала payload) |
| payload | переменно | байты секций подряд в порядке таблицы |
| crc32 | u32 | CRC32 (IEEE, `0xEDB88320`) по всем предыдущим байтам; вектор `"123456789"` → `0xCBF43926` |

Детерминизм: `SaveFile::encode` **сортирует секции по имени** (байтово) и кладёт
payload в этом порядке — один и тот же `SaveFile` всегда даёт одни и те же байты;
`SaveFile::parse` принимает любой порядок таблицы и сортирует секции после
разбора, поэтому `encode(parse(x)) == x` для канонического файла. API:
`SaveFile::new(metadata)`, `set_section` (замена по имени) / `add_section`
(ошибка на дубликат), `section`, `section_bytes`, `section_mut`,
`remove_section`, `sections()` (отсортированы), `encode()`, `parse(bytes)`,
`Section::new(name, version, bytes)` / `.required()`.

Строгий разбор: неверный magic → `BadMagic`, чужая версия → `UnsupportedVersion`,
неизвестные флаги → `UnknownFlags` / `UnknownSectionFlags`, дубликат секции →
`DuplicateSection`, диапазон секции вне payload → `SectionOutOfBounds`, секция
> `MAX_SECTION_BYTES` (64 МиБ) → `SectionTooLarge`, файл > `MAX_FILE_BYTES`
(256 МиБ) → `FileTooLarge`, несовпадение CRC → `ChecksumMismatch { expected,
actual }`, любое усечение → `Truncated { what, needed, available }`; паник нет
(проверено перебором всех префиксов и всех одиночных битовых ошибок в тестах).

### 6.2. Слоты (`gwe_save::slot`)

Слоты лежат в каталоге сейвов (`SlotManager::new(dir)`; приложение обычно берёт
`SlotManager::for_appdata(root)` = `<root>/appdata/saves`): файл
`<slot>.gwesave` (`SLOT_EXTENSION = "gwesave"`).

- **Имя слота** (`validate_slot_name`): 1..64 символа `a-z`, `A-Z`, `0-9`, `_`,
  `-`; точки, пробелы, `/`, `\`, управляющие символы и зарезервированные имена
  устройств Windows (`CON`, `NUL`, `AUX`, `PRN`, `COM1..9`, `LPT1..9`, без учёта
  регистра) отклоняются — обход каталога невозможен (`../evil`, `a/b` и т.п.).
- **Запись** (`SlotManager::save(slot, &SaveFile)`): сначала кодирование (ошибка
  кодирования каталог не трогает), затем временный файл `.<slot>.<pid>.<n>.part`
  в том же каталоге, `write_all`, `fsync` (`sync_all`), `rename` поверх цели
  (на Windows атомарная замена существующего файла; на Unix дополнительно
  best-effort `fsync` каталога). При любой ошибке временный файл удаляется,
  прежний слот остаётся нетронутым. Пустое `metadata.slot` заполняется именем
  слота.
- **Чтение** (`load`): `NotFound { slot }`, если файла нет; ошибки формата —
  `SlotError::Save(SaveError)` (в т.ч. `ChecksumMismatch` для битого CRC).
  `load_bytes` отдаёт сырые байты без разбора.
- **Список** (`list`): все `*.gwesave` каталога, отсортированы по имени слота;
  отсутствующий каталог = пустой список; `.part` игнорируются; битый/усечённый
  слот всё равно попадает в список с `metadata = None`, `error = Some(текст)`
  (`SlotInfo::is_valid() == false`) и не ломает листинг. `delete`, `exists`,
  `ensure_dir`, `path_for`, `dir`.
- **Проверка существующего файла (план 70 S1/S2, 70A/A1, `cce64e9`):** перед заменой/удалением
  kind-scoped менеджер (`for_appdata_kind`) классифицирует существующий файл через
  `probe_file`: `Absent` (только `ErrorKind::NotFound`), `Kind` (совпал либо
  `ForeignKind`) или `Uncertain(FileUncertainty::{Busy{kind,message}, Corrupt{message},
  AmbiguousFormat, NotAFile})` → отказ `SlotError::UnknownKind` («busy or unreadable»,
  «corrupt», «ambiguous format», «not a regular file»). Проверка идёт до создания `.part`
  и повторно (`verify_target`) после хука перед `rename`. `delete` удаляет только файл
  своего каталога; унаследованный legacy-файл неявно не удаляется → `LegacyOnly`,
  явный выбор источника — `delete_source(slot, SlotSource::{Own,Legacy})`. `exists`
  считает неопознанный существующий файл занятым именем; `list`/`slot_files` скрывают
  чужой/непроверяемый legacy (другой тип, неопознанный файл), а свой унаследованный
  legacy-слот виден отдельной записью (план 70 S2, ниже).
- **Один ключ слота и явный источник (план 70 S2):** имя слота разрешается
  регистронезависимо — `SlotManager::resolve(slot) -> ResolvedSlot { key, name, source }`:
  `key` — канонический ключ в нижнем регистре (`CaseA`/`casea` → `casea`), `name` —
  написание файла на диске (отображаемое имя), `source` — `SlotSource::Own` (каталог
  `client`) или `SlotSource::Legacy` (общая папка `appdata/saves`). Свой каталог
  предпочитается общему. `load`/`load_bytes`/`exists`/`delete`/`read_slot_source`/
  `delete_source`/`load_bytes_source` ищут файл по имени без учёта регистра (точное
  написание в приоритете); `slot_entries()` отдаёт `(ResolvedSlot, PathBuf)` для листинга.
  `list()`/`slot_entries()`/`slot_files()` показывают унаследованный legacy-файл своего
  типа **отдельной записью** с `SlotInfo::source = SlotSource::Legacy`, даже когда в
  `client` есть своя версия того же имени (сортировка по имени, затем `Own` перед
  `Legacy`). Конфликт имён, различающихся только регистром, обнаруживается заранее:
  `encode_for_slot`/`save` при существующем файле с другим написанием в своём или общем
  каталоге возвращают `SlotError::CaseCollision { slot, existing, source }` до кодирования
  и записи (точное написание файла разрешено — это повторное сохранение). В приложении
  то же отсечение делает `save_app::io::prepare_save` до снятия снимка (в т.ч. для
  ожидающей записи другого написания). `delete` по-прежнему удаляет только свою версию:
  слот, существующий лишь как legacy, → `LegacyOnly`; удалить его можно только явно —
  `delete_source(slot, SlotSource::Legacy)` или `saves delete <slot> legacy`.
- Временные файлы — `*.part`, они не считаются слотами.

Замер (2026-12-25, тест `slot::tests::synthetic_two_megabyte_payload_encode_decode_budget`,
2,17 МБ синтетического payload из трёх секций): `encode` ~3,5–4,4 мс, `parse` ~3,0 мс;
`SlotManager::save` (encode + запись + fsync + rename) ~6,6–6,9 мс, `load` (чтение +
разбор) ~3,6 мс. Бюджет плана 44 §1.8 (encode ≤ 20 мс, load ≤ 50 мс на 1000
агентов) ядро контейнера укладывает с запасом; реальные данные мира (44A) ещё не
замерялись.

### 6.3. Байтовый writer/reader (`gwe_save::codec`)

`Writer` — LE-примитивы: `u8 i8 u16 i16 u32 i32 u64 i64 f32 f64 bool string
bytes vec2 vec3`, `len()`, `is_empty()`, `as_slice()`, `raw(&[u8])` (сырые байты
без префикса), `into_vec()`, `from_vec()` (для инкрементальной дописки).
`Reader` — симметричные чтения, все с проверкой границ: `u8 i8 u16 i16 u32 i32
u64 i64 f32 f64 bool bytes bytes_limited str str_limited vec2 vec3`, плюс
`remaining()`, `is_empty()`, `position()`, `at(data, pos)`, `read_exact(n, what)`.
Ошибки: `Truncated { what, needed, available }`, `InvalidBool`, `InvalidUtf8`,
`LimitExceeded { what, value, limit }`. `f32`/`f64` — сырые биты.

### 6.4. Формат чистых таблиц (`gwe_save::value`) — бинарный `w:table`/`r:table`

Модель: чистое значение — `bool`, число, строка или таблица с ключами
`число`/`строка`/`bool` и значениями тех же типов (`nil` в таблице Lua не
хранится — отдельного тега нет, `0x00` зарезервирован и отвергается).
Таблицы — арена `TableGraph` (id `u32`), поэтому общие ссылки и циклы
представляются явно: таблицы нумеруются в порядке первого обхода (0, 1, 2, ...),
повторная встреча уже записанной таблицы (общая или цикл) даёт `REF` с этим
номером.

Теги (байт тега + payload, little-endian):

| тег | имя | payload |
|---|---|---|
| `0x01` | `FALSE` | — |
| `0x02` | `TRUE` | — |
| `0x03` | `INT` | `i64` (8 байт) |
| `0x04` | `FLOAT` | `f64`, сырые биты IEEE-754 (NaN-пейлоад/`-0.0` сохраняются) |
| `0x05` | `STRING` | `u32` длина + UTF-8 |
| `0x06` | `TABLE` | `u32` число записей, затем пары «ключ, значение» |
| `0x07` | `REF` | `u32` индекс таблицы (порядок `TABLE` в потоке, с 0) |

Ключи используют те же теги (`FALSE`/`TRUE`/`INT`/`FLOAT`/`STRING` только) и
пишутся в **каноническом порядке**: сначала числа по возрастанию (точное
числовое сравнение, без потери точности на границах `i64`), затем строки
(побайтово лексикографически), затем `bool` (`false`, `true`). Константы тегов —
`gwe_save::value::TAG_*`; тот же формат реализован в Lua-преноде (`w:table`/
`r:table`), совпадение байтов проверяется тестом
`tests/save_lua.rs::table_codec_matches_rust_value_format_and_roundtrips`.

Различение int/float: `Value::Int` всегда пишется как `INT`, `Value::Float` — как
`FLOAT` (модель Rust различает подтипы и roundtrip-ится бит-в-бит). LuaJIT хранит
все числа как double, поэтому Lua-слой нормализует: целое число в диапазоне `i64`
(включая `-0.0` как ключ) пишется `INT`, остальное (дробные, `±inf`, вне `i64`,
значение `-0.0`) — `FLOAT` битами; `NumKey::float` нормализует числовые ключи так
же, поэтому ключ детерминированно `INT` или `FLOAT`.

Декодер Rust (`TableGraph::decode`) строгий: ровно одно значение, без хвостов
(`TrailingBytes`), ключи строго по возрастанию (`KeysNotAscending` /
`DuplicateKey`), `REF` только на уже открытую таблицу (`DanglingRef`),
неизвестный тег → `UnknownTag`. Лимиты (`gwe_save::Limits`, по умолчанию):
`max_block_bytes` 16 МиБ (размер блока/значения), `max_section_bytes` 64 МиБ,
`max_string_bytes` 1 МиБ, `max_table_depth` 64 (корень — глубина 0),
`max_table_entries` 1 000 000 (суммарно по всем таблицам значения), `max_tables`
100 000, `allow_cycles` true. Превышение → `LimitExceeded { what, value, limit }`;
подделанный огромный счётчик записей даёт `Truncated` (проверка по остатку
входа до любых аллокаций).

### 6.5. Секция `Lua` (`gwe_save::lua`)

Payload секции `Lua` (версия секции `LUA_SECTION_VERSION = 1`): два списка
(`hook count` + блоки, `raw count` + блоки), каждый блок = `name: string`
(1..256 Б, без управляющих), `version: u32` (`BLOCK_FORMAT_VERSION = 1` —
версия обёртки записи, резерв на будущее), `data: bytes`. Списки: `hooks` —
блоки хуков `on_save` (по одному на отработавший хук, в порядке хуков) и `raw`
— блоки `gwe.save.write(name, fn)`. В каждом списке ≤ `MAX_BLOCKS = 1024`
блока, имя уникально внутри списка (одно и то же имя допустимо в обоих списках;
`find(name)` ищет сначала в `hooks`, затем в `raw`). Размер блока ≤
`max_block_bytes`, сумма ≤ `max_section_bytes`. **Версия данных модуля**
пишется самим модулем первым полем внутри `data` (например `w:u32(2)` в
`on_save` и `r:u32()` в `on_load`) — так требует план 44 §1.1/§1.6.

## 7. Lua API `gwe.save.*` (этап 44C)

Реализовано в `crates/gwe-lua-api/src/save/` (`LuaSave`, `mod io`), доступно
через `LuaApi::save()`.

### 7.1. Хуки и утилиты

| Lua | Значение |
|---|---|
| `gwe.save.on_save(fn)` | регистрирует `on_save(writer)`; вне модуля — `global`, `global#2`, ...; в модуле — `mod_a`, `mod_a#2`, ... (имя = имя блока в секции `Lua`) |
| `gwe.save.on_load(fn)` | регистрирует `on_load(reader)`; k-й хук модуля получает reader над k-м блоком этого модуля |
| `gwe.save.slot()` | имя текущего слота (`nil`, если хост не задал; `LuaSave::set_slot`) |
| `gwe.save.is_loading()` | `true` внутри `on_load` |
| `gwe.save.write(name, fn)` | внутри `on_save`: пишет именованный сырой блок `fn(writer)` |
| `gwe.save.read(name)` | внутри `on_load`: бинарная строка блока (хука или сырого) по имени, иначе `nil` (в т.ч. вне загрузки) |

Хуки хранятся на VM в порядке регистрации, привязаны к модулю (`__gwe_module` на
момент регистрации, в т.ч. если хук зарегистрирован из `mod.on_load()`). Хуки
одного модуля нумеруются внутри поколения (`#2`, `#3`, ...). Совпадение числа
`on_save`/`on_load` хуков в модуле — обязанность модуля: `on_load` без блока
пропускается и попадает в `LoadReport::missing_blocks` (без WARN), блок без `on_load` — в
`LoadReport::orphan_blocks` (с `WARN` в лог).

Ошибки хуков не ломают сейв (правило плана §1.3): каждый хук вызывается под
`pcall`, ошибка логируется `WARN` (target `gwe_lua`) и попадает в
`SaveCollection::failures` / `LoadReport::failures`; остальные хуки выполняются.
Упавший `on_save`-хук **ничего не сохраняет**: его частичные байты и сырые
блоки, записанные им через `gwe.save.write`, отбрасываются (сейв продолжается
без данных этого хука). Упавший `on_load`-хук оставляет состояние модуля как
было. Не дочитанные до конца байты блока при успешном `on_load` — предупреждение
в лог и `LoadReport::unconsumed`.

### 7.2. Writer (`w`, в `on_save` / `gwe.save.write`)

`w:u8(v) w:i8(v) w:u16(v) w:i16(v) w:u32(v) w:i32(v) w:u64(v) w:i64(v) w:f32(v)
w:f64(v) w:bool(v) w:string(s) w:bytes(b) w:vec2(x, y) w:vec3(x, y, z)
w:table(t[, opts]) w:len() w:raw()`.

- целые проверяются по диапазону (`u8` 0..255, `i16` -32768..32767 и т.д.);
  нарушение — Lua-ошибка с именем метода, например
  `gwe.save: writer:u8: value 300 out of range 0..255`;
- `u64`/`i64` принимают целое число или десятичную строку (числа LuaJIT — double:
  для точных 64-битных значений передавать строку `"18446744073709551615"`);
- `f32`/`f64` пишут сырые биты IEEE-754 (NaN/Inf/`-0.0` сохраняются);
- `string` — `u32` длина + UTF-8 (невалидный UTF-8 → ошибка конвертации, для
  бинарных данных `bytes`); `bytes` — `u32` длина + байты (допускает `\0` и
  любые байты; через границу Lua↔Rust бинарная строка идёт latin-1 отображением
  байт в кодовые точки U+0000..U+00FF, см. `save/io.rs`);
- `vec2`/`vec3` — 2/3 значения `f64`;
- `table(t[, opts])` — чистые данные в формате §6.4; `opts = { cycles = false }`
  запрещает циклы (общие ссылки по-прежнему пишутся через `REF`), ошибки:
  `cannot serialize <type> at <путь>`, `cannot serialize table key of type ...`,
  `cycle detected at <путь>`, `nesting depth limit N exceeded`, `entry limit N
  exceeded`, `table count limit N exceeded`;
- `len()` — сколько байт записано; `raw()` — бинарная копия буфера;
- лимит блока (`Limits::max_block_bytes`) проверяется на каждой записи:
  превышение — Lua-ошибка `gwe.save: writer:<метод>: block size limit N bytes
  exceeded (...)`, неудачная запись откатывается; лимит строки
  (`max_string_bytes`) — `string is N bytes (limit M)`.

### 7.3. Reader (`r`, в `on_load`)

`r:u8() r:i8() r:u16() r:i16() r:u32() r:i32() r:u64() r:i64() r:u64str()
r:i64str() r:f32() r:f64() r:bool() r:string() r:bytes() r:vec2() r:vec3()
r:table() r:remaining() r:eof()`.

Все чтения с проверкой границ: чтение за концом — Lua-ошибка
`gwe.save: reader:<метод>: truncated save data while reading ...`, не паника.
`r:u64()`/`r:i64()` возвращают Lua number (double; точно до 2^53, для больших
значений — округление), `r:u64str()`/`r:i64str()` — точную десятичную строку.
`r:string()` требует валидный UTF-8, `r:bytes()` возвращает произвольные байты
(включая `\0`), `r:vec2()`/`r:vec3()` возвращают несколько значений
(`x, y` / `x, y, z`), `r:table()` — таблицу из формата §6.4 (циклы/общие ссылки
восстанавливаются как те же таблицы; лимиты глубины/записей/таблиц — из
`Limits`).

### 7.4. Rust API для интеграции (пока не подключён в `gwe-app`)

`LuaApi::save() -> &LuaSave` (клоняемая ручка):

- `slot() / set_slot(Some("quick") | None)` — текущий слот для `gwe.save.slot()`;
- `is_loading() -> bool`, `limits() -> Limits`, `set_limits(Limits)` — лимиты
  writer/reader/таблиц (понижение удобно для тестов);
- `hook_counts() -> Result<(usize, usize)>` — число `(on_save, on_load)` хуков;
- `collect_save_sections() -> Result<SaveCollection>` — вызывает `on_save`-хуки по
  порядку, собирает `LuaSection` (`hooks` + `raw`), `hooks_called`, `failures`;
  `SaveCollection::to_section(&limits) -> Result<gwe_save::Section>` кодирует её
  как секцию `Lua` для `SaveFile::set_section`;
- `invoke_load_hooks(&LuaSection) -> Result<LoadReport>` — вызывает `on_load`-хуки
  с reader'ами на соответствующие блоки; `LoadReport { hooks_called, failures,
  missing_blocks, unconsumed, orphan_blocks }`;
- `drop_module(name) -> Result<usize>`, `begin_module_reload(name)`,
  `finish_module_reload(name, commit) -> Result<usize>` — жизненный цикл хуков
  модуля; `LuaApi::unload_module` и `LuaApi::reload_module_vfs` уже вызывают их
  (снятие/замена хуков при выгрузке и горячей перезагрузке с откатом).

**Что ещё не подключено (следующие этапы/интеграция):**

- `gwe-app` / `gwe-headless`: команды `save <slot>`, `load <slot>`, `saves`,
  CLI `--save/--load`, меню и горячие клавиши; вызовы `collect_save_sections` /
  `invoke_load_hooks` при сохранении/загрузке — не сделаны (это 44B-интеграция
  и 44D);
- 44A: единая модель `SaveState` мира/игрока (секции `World/Sim`, `Player`,
  `Inventory`, `Equipment`, `Trade`, `Dialogs`, `Items`, `Alife`, `Nav`,
  `Combat`, `Logic`, `Weather/Time`, `Anim`) — подсистемы пока не отдают
  `to_snapshot/from_snapshot` в `GWESAVE`;
- 44D: UI слотов, превью-скриншот, автосейв, F5/F9;
- 44E: `ObjectId` в сейвах, сеть/dedicated `--save/--load`, миграции формата;
- документация Lua API (`docs/lua_api.md` + `docs/lua_api.en.md`) — раздел `gwe.save` описан
  1:1 (RU/EN).

## 8. Ограничения и отличия от снапшота `GWESNAP\0`

- `GWESAVE\0` — новый формат: секции именованные (`Section { name, version,
  flags, bytes }`, до 64 шт.), есть метаданные слота/уровня/отпечатка; старый
  `GWESNAP\0` (`docs` раздел 1–2) остаётся для `gwe-headless --save-snapshot`.
- Отпечаток уровня (`fingerprint: [u8; 16]`) и метаданные — это данные; их
  **сверка при загрузке** (уровень/отпечаток/версия формата/обязательные секции
  `SECTION_FLAG_REQUIRED`) — задача загрузчика приложения, в ядре только
  хранение/валидация структуры.
- Lua-секция хранит только байты, записанные хуками (и `gwe.save.write`); никакой
  автоматической сериализации глобалов Lua-VM нет (см. раздел 3).
- Ядро ничего не знает о GPU/ресурсах и мире; сейв самодостаточен только вместе
  с секциями подсистем (44A).
- Лимиты по умолчанию: 16 МиБ на блок/значение `table`, 64 МиБ на секцию/`Lua`-
  секцию, 1 МиБ на строку, глубина таблиц 64, 1 000 000 записей, 100 000 таблиц,
  файл ≤ 256 МиБ, ≤ 64 секций, ≤ 1024 блоков в каждом списке `Lua`; слот —
  ≤ 64 символов.
- Проверки: `cargo test -p gwe-save` (20 тестов) и `cargo test -p gwe-lua-api`
  (128 тестов, включая `tests/save_lua.rs` — 11 тестов Lua-слоя); замер Lua-таблицы
  из 2000 записей: ~160 КБ, encode (hook) ~28–34 мс, decode ~24 мс на машине
  разработки (обмен идёт по одной записи через границу Lua→Rust).

## 9. Сейвы выделенного сервера (`gwe-headless --dedicated --save/--load`, волна 44E)

`--save <slot>` / `--load <slot>` (аддитивные алиасы `--save-slot` / `--load-slot`) пишут и
читают полноценный слот **`GWESAVE\0` v1** — `<root>/appdata/saves/<slot>.gwesave`
(`gwe_save::SlotManager`, атомарная запись `.part` + fsync + rename, имя слота проверяется
`validate_slot_name`; путь вместо имени слота → ошибка `invalid save slot name ...`).
Реализация: `crates/gwe-headless/src/dedicated/save.rs` (секции, политика, загрузка, запись),
`crates/gwe-headless/src/dedicated/server.rs` (`start`/`finish`), кодеки сетевого состояния —
`crates/gwe-net-session/src/net_app/server_save/{mod.rs,codec.rs}` (`NetSession::encode_players_section`
/ `encode_items_section` / `encode_intents_section`, `decode_server_sections`,
`apply_server_sections`; данные `ServerPlayers::save_state`/`restore_state`,
`ServerAuthority::save_peer_actions`/`restore_state`, `NetSession::save_grace_snapshot` /
`host_restore_grace_sessions`). Протокол v4 и `PROTOCOL_VERSION` не менялись.

Секции (все версии 1, все с `SECTION_FLAG_REQUIRED`, контейнер сортирует их по имени):

| секция | payload |
|---|---|
| `Meta` | `kind` = `gwe-dedicated-server`, версия meta (1), имя уровня + 16-байтовый `fingerprint` (формула v3: `[0..8]` = `combined_hash` с `manifest_version`/`manifest_hash`, `[8..16]` = FNV-1a по версии профиля, версии и хешу манифеста, имени уровня и трём хешам с солью `GWESAVE level fingerprint v3`), `protocol_version` (6), `sim_tick`, `sim_hz`, `agents`, число серверных тиков, счётчики `players`/`items`, сводка `[server]`-настроек (name, max_clients, reconnect_grace_s, snapshot_hz, interest_radius/hysteresis, send_budget_kbps, near_fraction, far_rate_divisor, idle_rate_divisor, lan_beacon, lan_port, tick_rate), флаги мира (ALife, Lua-модуль, combat), `saved_at_ms`, `engine_version` |
| `World` | байты детерминированного снапшота `WorldSim` (`GWESNAP\0` v2, `gwe-sim/src/sim_snapshot.rs`, см. §2) |
| `Players` | `ServerPlayers`: тик симуляции игроков, опциональный хост-игрок, по каждому пиру — `PlayerState` (позиция/скорость/yaw/pitch/grounded/flags, `acked_seq`), `last_accepted_seq`, `last_applied_seq`, `commands_applied`, очередь необработанных `InputCommand` (≤ `MAX_INPUT_QUEUE` = 64, с флагами jump/run/sprint), плюс удерживаемые reconnect-сессии (`token`, `name`, `peer`, `remaining_ms`) |
| `Items` | `ServerItems`: все предметы (ключ `ITEM_KEY_BASE + spawn_id`, `spawn_id`, `section`, `count`, позиция, `visual_ids`, `taken_by`) и инвентари пиров (секция + количество) |
| `Intents` | `ServerAuthority`: по каждому пиру `joined`/`alive`/`armed`, `ammo` (≤ `MAX_AMMO` = 30), `reload_until_ms`, `last_fire_ms`, `last_seq`, `tokens` (0..10), `last_token_ms`, плюс база часов сессии `now_ms` |

**Политика секций** (`validate_sections`): известные секции обязательны и должны иметь версию
payload 1 (`section 'X' has payload version N (supported 1)`); неизвестная секция **без**
`SECTION_FLAG_REQUIRED` сохраняется (`LoadedSave::unknown`) и записывается обратно при следующем
`--save` (имя, версия и байты как были); неизвестная **обязательная** секция → отказ
`unknown required section '...' (written by a newer engine?)`.

**Загрузка** (`load_save`, до старта прослушивания; любая ошибка → сообщение и код выхода 2):
1. Источник: значение, валидное как имя слота (`validate_slot_name`), читается из
   `<root>/appdata/saves/<slot>.gwesave` (`SlotManager::load_bytes`, нет файла → `save slot
   '<slot>' not found ('<path>')`); иначе значение трактуется как путь (относительный — от
   `--root`).
2. **Legacy `GWESNAP\0`**: файл по пути, начинающийся с `GWESNAP\0`, грузится **world-only**
   (`sim.load_snapshot`, совместимость конфига — как в 23A) с логом `dedicated: legacy GWESNAP
   snapshot loaded path='...' bytes=N tick=T agents=A | world only: players/items/intents are
   not restored`. Слот, в котором лежит `GWESNAP\0`, отвергается с подсказкой передать путь
   напрямую (`save slot '...' holds a legacy GWESNAP snapshot, not a GWESAVE container ...`).
3. `SaveFile::parse` (magic/версия/флаги/CRC32/границы), метаданные контейнера (уровень,
   `fingerprint`), политика секций, `Meta` (`validate_meta`: уровень, отпечаток, протокол,
   число агентов, hz/`tick_rate`, ALife, Lua-модуль, combat), декодирование `Players`/`Items`/
   `Intents` (`NetSession::decode_server_sections` — все лимиты, NaN/∞, дубликаты, домены peer
   id, `key == ITEM_KEY_BASE + spawn_id`, очередь ≤ 64, `ammo`/`tokens`), сверка счётчиков
   `Meta` с секциями и тика контейнера с `Meta.sim_tick`.
4. Только после всех проверок — `sim.load_snapshot(World)` (сверка `sim.tick == meta.sim_tick`),
   затем после `configure_players`/`configure_items` — `NetSession::apply_server_sections`
   (валидирует ещё раз, восстанавливает `ServerPlayers`, `ServerAuthority` с пересчётом
   таймеров `reload_until_ms`/`last_fire_ms`/`last_token_ms` на новые часы сессии, предметы и
   инвентари, удерживаемые reconnect-сессии). Ошибка на любом шаге прерывает старт — мир и
   сессия не остаются частично изменёнными.

**Reconnect после загрузки** (правило): сохранённые игроки восстанавливаются в
`ServerPlayers`/`ServerAuthority` и **удерживаются в reconnect-таблице** (механизм 23C, §14.2
`docs/net.md`). При `--save` удерживаемые grace-записи сохраняются с остатком окна, а
присоединённые клиенты с токеном (`ResumeHello`) — с полным окном `[server] reconnect_grace_s`.
После `--load` остаток урезается до текущего `reconnect_grace_s`; `0` (grace выключен) —
сохранённые игроки отбрасываются. Клиент с сохранённым токеном в пределах окна **резюмирует**
сессию: получает восстановленные позицию/патроны/инвентарь и полный базовый ресинк; свежий
клиент спавнится заново (удерживаемое состояние «паркуется» на свободный высокий peer id, как
в 23C). Сохранённые игроки без токена (старые v4-клиенты, не запрашивавшие resume) при загрузке
отбрасываются: их подобранные предметы остаются `taken` (дубликатов подбора нет), инвентарь
удаляется, мир и предметы сохраняются. Флаг `--net-demo-item` при `--load` игнорируется
(демо-предмет уже в секции `Items`, если он был). Счётчики summary (joins/интенты/события)
после загрузки начинаются заново — это статистика текущего запуска.

**Логи**: `dedicated: save written slot='...' path='...' bytes=N sections=5 [Intents, Items,
Meta, Players, World] tick=T players=P items=I unknown=0 [] | encode=X ms write=Y ms`;
`dedicated: save loaded slot='...' path='...' bytes=N sections=5 [...] tick=T players=P
items=I unknown=0 [] | read=X ms decode=Y ms world=Z ms`; `dedicated: save session restored
players=P held=H dropped=D items=I authority_peers=A | apply=W ms`; финальная строка
`dedicated: summary ... | save slot='...' bytes=N sections=5 tick=T players=P items=I
encode=X ms write=Y ms`.

**Ограничения**: Lua VM и Lua-хуки `gwe.save.on_save`/`on_load` сервер не вызывает (модуль
открывается заново, как в 23A); периодического сохранения нет — только на штатном завершении
(`--frames`, Ctrl+C/SIGINT); состояние репликации (object id, базовые тики) не сохраняется —
после загрузки каждый клиент получает полный базовый снапшот заново; счётчики интентов/RPC не
сохраняются; `--save` принимает только имя слота.

**Тесты и замеры** (2026-12-28, `cargo test --offline -p gwe-headless -p gwe-net-session`):
- `gwe-net-session::net_app::server_save::tests` (10): roundtrip `Players`/`Items`/`Intents`
  бит-в-бит (флаги jump/run/sprint, хост-игрок, `taken_by`, инвентари), все префиксы усечения
  и хвостовые байты, бит-флипы/мусор без паник, чужая версия payload, NaN/∞/оси вне `-1..=1`,
  SERVER/NONE-пиры, дубликаты, очередь > 64, нулевой/дублирующий токен, grace > 600 с, ключ ≠
  `ITEM_KEY_BASE + spawn_id`, `count`/строки/виды/владельцы, `ammo > 30`, `tokens` вне 0..10.
- `gwe-headless::dedicated::tests::save` (7): имена слотов; roundtrip и проверки `Meta`;
  политика секций (неизвестная опциональная сохраняется и пишется обратно, неизвестная
  обязательная / битая версия / отсутствующая секция / битый CRC / усечение / magic);
  реальный `factory` (16 агентов): save → load с игроком/предметом/патронами/`taken_by`/
  инвентарём и resume по сохранённому токену (полный ресинк, повтор `seq` → `duplicate`,
  повторный pickup → отказ); загрузка с `reconnect_grace_s = 0` (игроки сброшены, предмет
  остался `taken`, свежий клиент — полный магазин и спавн); детерминизм `save → load → 4 тика`
  (тик и позиции агентов бит-в-бит равны эталонному прогону 14 тиков); legacy `GWESNAP` по
  пути (world-only), слот с `GWESNAP`, сохранение неизвестной секции `Mods` при пересохранении,
  отказы при несовпадении уровня/числа агентов.
- `dedicated::tests::integration::dedicated_save_and_load_slot_roundtrip`: слот `factory`
  (8 агентов, 20 тиков) — секции `[Intents, Items, Meta, Players, World]`, позиции агентов и
  тик побитово точно, продолжение `sim_tick = saved + 3`, отсутствующий слот и путь вместо
  имени слота — понятные ошибки.
- Замеры (debug `gwe-headless`, `factory`, loopback):
  - 16 агентов + 1 игрок + 1 предмет (тест): слот **8 430 Б**; load `read=0.07 мс`,
    `decode=0.04 мс`, `world=0.49 мс`, `session=2.49 мс` (пересоздание контроллера пира);
  - 64 агента + 1 игрок + 1 предмет (реальный прогон): слот **28 667 Б**, `encode=0.05 мс`,
    `write=1.10 мс`; load `read=0.08 мс`, `decode=0.09 мс`, `world=1.22 мс`, `session=2.57 мс`;
    пересохранение после загрузки (без игроков, 1 предмет): 28 442 Б, `encode=0.05 мс`,
    `write=1.78 мс`;
  - 1000 агентов, 0 игроков (реальный прогон): слот **423 423 Б (0.40 МБ)**, `encode=0.71 мс`,
    `write=2.45 мс`; load `read=0.18 мс`, `decode=0.59 мс`, `world=2.20 мс`, `session=0.02 мс`.

## 10. Волна 44A: состояние мира и конвейер сейвов в `gwe-app`

Реализация: `crates/gwe-app/src/save_app.rs` (секции, метаданные, слоты, загрузка),
`crates/gwe-app/src/main.rs` (CLI `--save`/`--load`, `--exec`, окно/headless),
`crates/gwe-app/src/console_host.rs` (команды `save`/`load`/`saves`),
`crates/gwe-app/src/sim_app.rs` (`SimRuntime` clock/accumulator),
`crates/gwe-app/src/items_app.rs` (`ItemsApp` секция `Items`),
`crates/gwe-app/src/hud_app.rs` (UI-состояние HUD),
`crates/gwe-net-session/src/{player.rs,player_clock.rs}` (аддитивные
аксессоры состояния игрока/часов), `crates/gwe-lua-api/src/{gameplay/**,trade,dialogs}`
(`encode_state`/`decode_state` общих ручек).

### 10.1. Формат и секции (`GWESAVE\0` v1, `SaveFile`/`Section`)

Имя слота — `appdata/saves/<slot>.gwesave` (`SlotManager::for_appdata(root)`,
`<root>/appdata/saves`). Все секции — `Section { name, version = 1, flags, bytes }`;
`SECTION_FLAG_REQUIRED` стоит на обязательных/записанных секциях. Числа —
little-endian, `string` = `u32` длина + UTF-8, `bytes` = `u32` длина + байты,
`f32`/`f64` — сырые биты IEEE-754. Каждая секция читается с проверкой границ и
хвоста (`trailing bytes` → ошибка), без паник.

| секция | версия | обязательна | payload |
|---|---|---|---|
| `World/Sim` | 1 | если есть `--sim` | `level` string, `agents` u32, `hz` u32, `dt` f32, `ticks` (счётчик `SimRuntime`) u64, `accumulator` f64, `snapshot` bytes — детерминированный `WorldSim::save_snapshot()` (`GWESNAP\0` v2: агенты/ECS/физика, nav, ALife, Lua-мета, бой, логика, счётчики); см. §2 |
| `Player` | 1 | если `present` | `present` bool; при `true`: `PlayerConfig` (19 f32: walk/run/sprint speed, ground accel/friction, air control, gravity, jump speed, eye height, capsule half height/radius, max slope, max step height, step rise speed, snap to ground, mouse sensitivity, max pitch, fov, start yaw), `position`/`velocity`/`horizontal_velocity`/`spawn`/`prev_position` (по 3 f32), `yaw`, `pitch`, `grounded`, `jump_buffer`, `pending_jump`, `alpha`, clock `acc` f64 + `alpha` f32 |
| `Actor` | 1 | да | `hp`, `max_hp`, `stamina`, `max_stamina` (f32), `ammo`, `max_ammo` (u32) |
| `Inventory` | 1 | да | `count` u32, пары `section` string + `count` u32 (в порядке вставки), `money` i64 |
| `Equipment` | 1 | если есть Lua-пас | `slots` (u32 count, `slot` u8 + `section` string), `upgrades` (u32 count, `item` string + u32 count узлов + `node` string); пересобирается на загруженном `EquipmentDb` (конфиги уровня) |
| `Trade` | 1 | если есть Lua-пас | флаг/значение `max_weight_override`, `market.max_weight`, число торговцев; на торговца — полный `TraderDef` (id, file, опциональные buy/sell_condition, buy_supplies, price_profile, condition_factor, discounts, discount_section/buy/sell, buy/sell whitelist, goods) + текущий stock (пары section/u32) |
| `Dialogs` | 1 | если есть Lua-пас | активный диалог (`present` + id, phrase, steps u64, finished, finish_reason, replies[`DialogReplyInfo`], script_text), `events`, `infos`, `facts`, `relation` i32, `faction` |
| `Items` | 1 | да | `present` bool; при `true`: число мировых предметов, на предмет — `spawn_id` u32, `section` string, `count` u32, позиция (3 f32), `visual_index` (`Option<u32>`), `taken` bool; скрытые визуалы (`u32` count + id), счётчик `taken` (сверяется с флагами) |
| `HUD` | 1 | нет | `present` bool; при `true`: `inventory_open` bool, `selected` u32, `scroll` f32 |
| `Weather/Time` | 1 | да | `count` u32 + пары `name`/`value` для `r_weather`, `r_weather_hour`, `r_weather_fx`, `r_lightning`, `r_flares`, `r_sky`, `r_rain`, `r_clouds`, `r_clouds_mode`, `r_cloud_density`, `r_cloud_opacity`, `r_cloud_shadow`, `r_cloud_shadow_strength`, `r_cloud_speed`, `r_cloud_scale`, `r_clouds_quality`, `r_water`, `r_water_mode`, `r_fixed_time` (неизвестное имя/дубликат → ошибка) |
| `Lua` | 1 | да | `LuaSection` (44C): блоки `on_save`-хуков + сырые блоки `gwe.save.write`; пустая секция = `8` байт (0 hooks, 0 raw) |
| `LuaMeta` | 1 | нет | `present` bool; при `true`: `count` u32 + имена загруженных модулей (диагностика) |

Метаданные контейнера: `slot`/`display_name` (= имя слота), `level` (имя уровня),
`fingerprint` `[u8;16]`, `tick` (`WorldSim.tick`, 0 без `--sim`), `game_time_ms =
tick * 1000 / hz`, `hours = game_time_ms / 3 600 000`, `saved_at_ms` (Unix мс),
`engine_version` (`CARGO_PKG_VERSION`). Календаря/игровых суток в GWE нет:
`game_time_ms`/`hours` — производные от тика симуляции.

**Отпечаток уровня**: `SaveIdentity::from_identity(net_app::LevelIdentity)` —
`[0..8]` = `combined_hash()` (FNV-1a по `configs_hash`/`geom_hash`/`cform_hash`/
`manifest_version`/`manifest_hash`), `[8..16]` = FNV-1a по версии манифеста,
его хешу, имени уровня и трём хешам с солью `"GWESAVE level fingerprint v2"`.
Файлы и манифест считаются тем же `net_app::level_identity`, что и рукопожатие
сети: `configs_hash` покрывает версионированный манифест эффективных игровых
определений (все секции конфигов) и нормализованный `level.ltx` (план 95 N3).
Сейв, записанный с другим манифестом или другой версией отпечатка, отвергается
проверкой `fingerprint mismatch` (в сообщении названы файлы и манифест).

**Неизвестные секции**: при загрузке секция без флага `REQUIRED` игнорируется
(лог `info`) и сохраняется в `SaveStore`; следующий `save` записывает её обратно
(байты и версия как были, кроме коллизии имени с текущей секцией — тогда
предупреждение и drop). Неизвестная секция с `SECTION_FLAG_REQUIRED` → отказ
(`unknown required section`). Известная секция с другой версией payload → отказ
(`section 'X' has payload version N (supported M)`).

### 10.2. Конвейер сохранения/загрузки

**Сохранение** (`save_to_slot`): сборка секций из живых подсистем → `SaveFile::encode`
(сортировка секций по имени, CRC32) → `SlotManager::save` (атомарная запись:
временный `.part`, fsync, rename; при ошибке старый слот не тронут). Ошибка
кодирования/записи не оставляет частичный файл.

**Загрузка** (`load_slot`) — сначала проверки, потом изменения:
1. `SlotManager::load` — `SaveFile::parse`: magic, версия формата, флаги, CRC32,
   границы секций (битый/усечённый/чужой файл → ошибка без изменений мира).
2. Метаданные: имя уровня и `fingerprint` текущего уровня (смена
   `level.geom`/`level.cform`/`level.ltx`/`system.ltx` → `fingerprint mismatch`;
   другой уровень → `save is for level ...`).
3. Таблица секций: известность/версии, обязательные секции (`Player`, `Actor`,
   `Inventory`, `Items`, `Weather/Time`, `Lua`), неизвестные (см. §10.1).
4. Декодирование/валидация payload до мутаций: `World/Sim` (сверка
   level/agents/hz/dt с текущим `SimRuntime`), `Player` (все float finite,
   капсула/глаз > 0), `Weather/Time` (имена из списка), `HUD`, `LuaMeta`,
   `Lua` (`LuaSection::from_section`; непустые хуки без Lua VM → ошибка).
   Проверки применимости: `World/Sim` требует `--sim`, `Player` с `present=true`
   требует `--play`, секции `Equipment`/`Trade`/`Dialogs` требуют Lua-пас,
   непустая `Lua` — Lua VM (`--ui-lua`).
5. Применение: `World/Sim` → `WorldSim::load_snapshot` (валидирует снапшот до
   мутации) + часы `SimRuntime`; `Player` → `restore_state` + конфиг/буфер
   прыжка/часы/интерполяция; `Actor`/`Inventory` (при отсутствии ручек payload
   всё равно валидируется на временном состоянии); `Equipment` (сборка во
   временном `EquipmentState`, коммит только при успехе), `Trade` (регистрация
   сохранённых `TraderDef`, stock, лимит), `Dialogs` (валидация до замены);
   `Items` (мир/скрытые визуалы/счётчик; куллер получает `clear_hidden_visuals`
   + скрытие); `HUD` (если HUD есть, иначе WARN); `Weather/Time` (`reg.set` —
   рантайм-слой cvars применит погоду/время на следующем кадре; при старте
   `--load` `cfg` синхронизируется до создания рендерера); Lua-хуки
   `invoke_load_hooks` в порядке регистрации (`load`-ошибки хуков — WARN и
   `LoadSummary::lua_failures`, не отказ); `LuaMeta` — сравнение списка модулей
   (информационно).
6. Неизвестные секции → в `SaveStore`.

**Границы транзакции**: ошибки контейнера/метаданных/версий/применимости и
ошибки декодирования проверяемых на этапе 4 секций не меняют живое состояние.
`World/Sim` валидируется целиком до мутации. Ошибка в применении более поздней
секции после успешного восстановления мира (например, кастомный payload с
валидным CRC, несовместимый с текущей БД экипировки) может оставить уже
применённые секции применёнными — межсекционного отката нет. Ошибки Lua-хуков
не прерывают загрузку.

**Детеминизм симуляции**: `SimRuntime::new_with_combat` теперь задаёт
`plan_budget_us = 0`, `nav_budget_us = 0` (счётные лимиты `plan_budget`/`nav_budget`
по 32 остаются): тик не зависит от загрузки машины, и продолжение после
`save → load` бит-в-бит совпадает с прогоном без сохранения.

**Что НЕ сохраняется** (осознанно/пока нет):
- GPU-ресурсы, текстуры, шейдеры, рендер-пайплайны, окно, звук — не состояние мира.
- Lua VM целиком: переменные модулей/замыкания/таймеры/очереди событий VM —
  только через `gwe.save.on_save/on_load` (`Lua` секция) и `gwe.save.write/read`;
  модуль без хуков стартует заново (предупреждение/`missing_blocks` в логе).
  Реестры `gwe.dialogs` предикатов/действий и `LuaMeta`-модули — из конфигов/скриптов.
- Погода `weather_dynamic` (парсер `weathers/weather_dynamic_sections.ltx` есть в
  `gwe-render`, но в рантайм приложения/рендерера не подключён), `weather_cycle`
  (только CLI/`cfg`, не cvar) — не сохраняются; сохраняются перечисленные
  weather/sky/cloud/water/rain/fixed-time cvar'ы.
- Навигационный граф/статика уровня, `foliage`/`water` поля — выводятся из
  уровня, проверяются отпечатком.
- `--sim` рендер-агенты/`NpcSystem` (декоративный ринг), диагностические
  сэмплы времени тиков, статистика/оверлеи, кнопки/выделение диалогового окна
  (выделение активного диалога — UI-состояние, не сохраняется; сам диалог — в
  `Dialogs`), торговые/диалоговые UI-панели.
- Сетевые `ObjectId`/сессия/`ServerPlayers`/`ServerItems` в оконных сейвах `gwe-app` не
  сохраняются; dedicated-сервер пишет и читает их в `GWESAVE` (§9, 44E).
- Состояние `--free-cam` (поза/скорость), `--ui`/`--ui-lua` экраны, cvar'ы вне
  `Weather/Time` (они уже в архиве `gwe_settings.ltx`).

### 10.3. Интеграция в приложение

- **Окно (`--play`/`--sim`)**: `--load <slot>` применяется в `main()` после
  загрузки уровня/сима/игрока/предметов/Lua и до `--exec`, сети и первого кадра
  (ошибка → `error: --load <slot>: ...`, код выхода 2); `--save <slot>` пишется
  в `finish` окна только при штатном выходе с **установленным миром** (есть
  хотя бы один представленный кадр, `ExitReason::Normal`/`WindowClose`/`Escape`)
  до уничтожения состояния. **Политика снимка (план 90, L1, волна 90A):**
  отменённый старт (Escape/Close до окна, между окном и первым кадром или после
  публикации мира без представленного кадра), неустановленный мир и фатальная
  ошибка (сеть, `acquire_frame`, прерванный `present`, ошибка инициализации окна)
  **не пишут новый снимок** в основной слот; существующий файл слота остаётся
  побайтно цел. Уже принятые корректные фоновые записи (автосейв, F5, меню)
  всё равно завершаются с ограниченным ожиданием
  (`save_app::EXIT_FLUSH_TIMEOUT_MS` = 5 с; не дождавшиеся слоты перечисляются в
  предупреждении). Первая ошибка прогона сохраняется в диагностике и не
  перезаписывается более поздними; повторный `WM_CLOSE`/`CloseRequested` после
  уже обработанного выхода игнорируется и не создаёт повторную запись
  (`ExitSaveGate`). Нормальный выход при установленном мире с `--save` пишет
  слот как прежде; в stdout/лог печатается
  `exit: reason <normal|window-close|escape|cancelled|fatal> (world established: ...)`
  и при отказе — `save: exit snapshot for slot '<slot>' skipped (<причина>)`.
  Консольные `save <slot>` / `load <slot>` работают в рантайме
  (`load` обновляет куллер скрытых визуалов; при следующем кадре
  `RuntimeCvars::apply` применяет загруженные weather-кары к рендереру).
- **Headless (`--headless`, `--play --sim --headless`, `--frames`)**: `--load`
  работает как в окне; `--save` пишется в конце `run_headless`; `--exec`-хост
  тоже поддерживает `save/load/saves` (до старта цикла).
- **`--exec "save quick; load quick"` / `--exec "saves"`**: выполняются до
  первого кадра; `--exec` с `save` и `--save` используют один и тот же стор.
- **Куда пишется**: `<root>/appdata/saves/<slot>.gwesave` (каталог создаётся при
  первой записи). Неизвестные секции живут в `SaveStore` на протяжении сессии.

### 10.4. Тесты и замеры (2026-12-27, `cargo test -p gwe-app`)

- `save_app::tests`: контейнер/секции/неизвестные секции/битые файлы
  (CRC/усечение/magic/версия секции/отсутствующая обязательная секция/
  несовпадение уровня и отпечатка/имена слотов `../evil` и `a/b`), roundtrip
  ручек `Inventory`/`Actor`/`Equipment`/`Trade`/`Dialogs`, `ItemsApp`
  (подбор → save → load, `encode(decode(x)) == x`, усечение), Lua-хуки
  (`on_save` c ошибкой + `gwe.save.write`/`read` + `is_loading`, чистый VM на
  `on_load`), погода/время, `Player` payload (конфиг/позиция/скорость/взгляд/
  буфер прыжка/часы; отказ на NaN/усечении).
- Реальные уровни (`D:\Games\GlobalWarRust`, тесты пропускаются, если файлов
  нет): `labx8` 4 агента — save/load + 8 тиков: состояние симуляции (секции
  `Sim`/`Nav`/`Alife`/`Lua`/`Combat`/`Logic` и счётчики) бит-в-бит равно
  эталону без сохранения; в секции `Counters` байты `PhaseTimes` (wall-clock
  тайминги фаз, 11 f64) отличаются — это диагностика, а не состояние мира;
  `labx8` `--play`-состояние (игрок + предметы + инвентарь/актёр + погода) —
  восстановление позиции/взгляда/денег/HP/патронов/подобранного предмета/
  скрытых визуалов/погодных cvar'ов.
- Замеры (2026-12-27, `dev` профиль воркспейса с `opt-level=2` у зависимостей):
  - `labx8` 4 агента (`World/Sim` + все секции): слот **4 434 Б**, encode
    **0.01 мс**, `save` (encode+fsync+rename) **~1.5–11 мс** (fsync), load
    **0.4 мс** (идентичность уровня уже в кэше стора);
  - `labx8` игрок+предметы+погода (без `--sim`): слот **4 425 Б**, encode
    **0.01 мс**, save **~2 мс**, load **0.11 мс**;
  - 1000 агентов `factory` (тест `real_level_factory_1000_agents_timing`,
    `--ignored --nocapture`): слот **459 556 Б (0.44 МБ)**, encode **0.64 мс**,
    `save` **11.68 мс** (с fsync), load **5.27 мс** — в бюджете плана
    (encode ≤ 20 мс, load ≤ 50 мс). Оговорка: первый вызов
    `SaveStore::identity()` в процессе хеширует файлы уровня тем же
    `net_app::level_identity`, что и сеть: `labx8` ~16 мс; для `factory`
    (`level.cform` 63 МБ) это добавляет время к первому `--save`/`--load`
    вне замеров encode/load (кэшируется на сессию).

### 10.5. Осталось (44E)

- **44D** реализован — см. §11 (UI слотов, превью `Preview`, F5/F9, автосейв).
- **44E**: `ObjectId`/сетевое состояние в сейвах, dedicated-сервер на
  `GWESAVE` (`gwe-headless --dedicated --save/--load`), миграции формата,
  серверные игроки/предметы — реализовано в 44E, см. §9 (оконные сейвы `gwe-app` сетевое состояние не включают).

## 11. Волна 44D: UI слотов, превью, F5/F9, автосейв (2026-12-27)

### 11.1. Меню сохранений (`gwe-ui` + `gwe-app`)

- **Панель** `gwe-ui::save_menu::build_save_menu` (860×600 dp, по центру):
  заголовок «SAVES (N)», виртуальный список слотов (26 dp строка), блок
  превью/метаданных выбранного слота (150 dp, перенос строк), строка
  статуса, кнопки **Save / Load / Delete / Close** и подсказки клавиш; один
  размер шрифта 14 dp (общий атлас глифов UI-паса, как у диалога/HUD).
- **Строки списка**: первая строка — синтетическая `New save: saveN`
  (`save1`, `save2`, … первый свободный слот; создаётся кнопкой Save/Enter),
  далее слоты каталога `appdata/saves` в порядке `SlotManager::list`
  (сортировка по имени, для одного имени `Own` перед `Legacy`). Маркеры:
  `[quick]` слот `quick` (F5/F9), `[auto]` слот `autosave`, `[invalid]` битый
  файл (ошибка разбора видна в превью), `[legacy]` унаследованный слот из
  общей папки `appdata/saves` (план 70 S2 — отдельная строка даже при своей
  версии того же имени; в превью — `source: legacy shared save …`).
  Метка слота: `слот | level '…' | tick N | X.X s game | N B | дата UTC`.
- **Навигация**: `Up`/`Down` — выбор слота (превью следует), `Enter`/`Space` —
  активация выбранного (Load для существующего валидного слота, Save для
  строки новой записи; для битого — статус с ошибкой), `Tab`/`Shift+Tab` —
  фокус кнопок (`Enter`/`Space` нажимают сфокусированную кнопку), `Escape` —
  закрыть панель (или отменить подтверждение удаления), мышь — наведение,
  выбор строки, кнопки, колесо — прокрутка; клик вне панели закрывает её
  (при подтверждении удаления — отменяет подтверждение).
- **Удаление с подтверждением**: первое нажатие Delete (кнопка / `Delete`) —
  режим подтверждения (`Confirm` / `Cancel`, статус «Confirm delete of slot
  '…'», в превью — предупреждение); повторное подтверждение (кнопка/`Enter`)
  возвращает действие `Delete(slot)` / `DeleteSource { slot, source }` и
  удаляет файл слота; `Escape`/`Cancel` отменяют. Строка legacy удаляется
  только через `DeleteSource` с `SlotSource::Legacy` (явный выбор источника,
  план 70 S2); подтверждение снимается, если строка с тем же именем и
  источником исчезла при обновлении списка. Битый слот загрузить нельзя, а
  kind-scoped `delete` его не удаляет (`UnknownKind` с причиной — план 70 S1;
  для удаления битого/неопознанного файла нужен отдельный recovery-API).
- **Интеграция**: `gwe-app/src/save_menu_app.rs` (`SaveMenuApp` — модель,
  retained-дерево, ревизия для кэша кадров, счётчики) встроен в UI-пас
  `ui_lua_app` (поле `save_menu`, ревизия в `FrameKey`, draw-лист
  добавляется после HUD/диалога и до панели консоли/оверлея статистики).
  Хост `gwe-app/src/save_ui.rs` выполняет действия через `save_app`
  (`save_to_slot`/`load_slot`/`load_slot_source`/`delete_slot`/
  `delete_slot_source`) и обновляет список. Загрузка строки legacy-источника
  идёт через `load_slot_source(slot, SlotSource::Legacy)`: импортируется
  унаследованный файл даже если своя ревизия этого процесса удалена (обычная
  загрузка по имени сообщает `the slot was deleted (revision 2)`, пока
  журнал процесса помнит удаление).
  Панель модальная: пока открыта, она забирает все клавиши/указатель,
  отпускает захват курсора и ставит игру на паузу; при закрытии захват
  восстанавливается (`should_restore_capture`).
- **Открытие**: CLI `--save-menu` (в `--headless` печатает «disabled»),
  консольная команда `savemenu [on|off|toggle|status]`, `--exec "savemenu on"`
  (нужен UI-пас: `--ui-lua`, `--console`, `--save-menu` или overlay-пас,
  лениво создаваемый окном). Если у окна нет UI-паса, `--save-menu` создаёт
  overlay-only Lua-пас (как `--console`/`--showfps`).

### 11.2. Секция `Preview` (аддитивно, обратная совместимость с 44A)

Необязательная секция верхнего уровня `Preview` (payload версии 1, флаг
`SECTION_FLAG_REQUIRED` **не** ставится; в `KNOWN_SECTIONS`, но не в
`REQUIRED_SECTIONS`). Формат — little-endian (`Writer`/`Reader`):
`has_actor` bool; `hp`, `max_hp`, `stamina`, `max_stamina` f32; `ammo`,
`max_ammo` u32; `money` i64; `inventory_stacks`, `inventory_items` u32;
`has_player` bool; `player_pos` 3×f32; `player_yaw`, `player_pitch` f32;
`world_items`, `picked_up`, `sim_agents` u32; `weather` string (≤128 Б).

- **Старые сейвы 44A** без `Preview` загружаются как раньше (проверка секции
  пропускается); в списке/UI у них `preview = None` («not available
  (pre-44D save)»). Старые читатели считают `Preview` неизвестной
  необязательной секцией и сохраняют её при перезаписи (механизм §10.1).
- **Валидация при загрузке**: `decode_preview` (границы, хвост, конечность
  float'ов, `picked_up ≤ world_items`); битый payload известной секции —
  ошибка загрузки (`save '<slot>': Preview: …`) до мутаций мира. В
  `SlotManager::list` битые файлы по-прежнему дают `metadata = None, error`.
- **Где показывается**: `saves` (строка ` | preview: HP …/… | AMMO …/… | money
  … | inv … stack(s)/… item(s) | player (x, y, z) yaw … pitch … | items …/…
  taken | agents … | weather …`), превью-блок меню сохранений, строка
  `save_app::SlotView` (`list_save_views`, `slot_row_label`,
  `slot_detail_text`, `preview_summary`).

### 11.3. Быстрые сохранение/загрузка (F5 / F9)

- Действия `ActionId::QuickSave` (`quick_save`) и `ActionId::QuickLoad`
  (`quick_load`) в `gwe-input`; дефолт — `F5` / `F9` в контексте `Gameplay`
  (в `Menu` не привязаны). Переназначаются `--bind quick_save=KeyK`,
  `--bind gameplay.quick_load=F8`, снимаются `--bind quick_save=none`;
  пишутся в `appdata/controls.ltx` (`quick_save|0|0|F5`, `quick_load|0|0|F9`).
- В окне (`--play` с захватом курсора, контекст `Gameplay`) `F5` пишет
  текущее состояние в слот **`quick`** (`save_to_slot`), `F9` — читает его
  (`load_slot`, включая куллер скрытых визуалов и Lua `on_load`). Ошибки —
  `WARN` в лог, состояние не меняется.
- **Защита**: F5/F9 не срабатывают при открытой консоли (консоль забирает
  ввод), при открытой панели сохранений, открытом модальном окне Lua-UI,
  открытом диалоге, на паузе и в контексте `Menu` (меню/пауза/UI). В
  headless F5/F9 недоступны (нет ввода) — используйте `save`/`load` через
  `--exec`/консоль.

### 11.4. Автосейв (`save_autosave`, `--autosave`)

- Cvar `save_autosave` (float `0..3600`, дефолт `0.0` = выкл, `archive`;
  регистрируется в `gwe-app/src/cvars_app.rs::register_save_cvars`) и флаг
  CLI `--autosave <секунды|off>` (пишется как `save_autosave=<v>`). При
  старте значение читает `RuntimeCvars` (`autosave_secs`, обновляется при
  смене cvar'а в рантайме).
- **Расписание**: `save_app::autosave::AutosaveTimer` — интервал в секундах
  переводится в целые тики 60 Гц (`ceil(secs*60)`, минимум 1); первый poll
  взводит таймер на текущем тике, запись — когда прошло ≥ интервала тиков.
  Тик берётся из симуляции (`--sim` — `rt.ticks()`), без неё — счётчик
  кадров окна / headless (60 Гц шаг). Ход симуляции назад (загрузка слота
  с меньшим тиком) перевзводит таймер без ложного срабатывания. Смена
  интервала перевзводит отсчёт.
- **Слот**: `autosave` (`appdata/saves/autosave.gwesave`) — атомарная запись
  тем же `save_to_slot` (`.part` + fsync + rename + CRC32), с секцией
  `Preview`.
- **Пропуск**: при `busy` (открыта панель сохранений или консоль) и в сторе
  без загруженного уровня (`SaveStore::level == None`) тик пропускается без
  записи и без ошибок (`AutosaveOutcome::Skipped`), счётчик `skips`.
- **Выключено (0)**: в кадре окна — ветка по `runtime.autosave_secs > 0.0`
  (одно сравнение float, без блокировок и записи); в headless cvar читается
  раз в 60 кадров (≈ раз в сим-секунду), при 0 — `Idle`. Нулевой оверхед.
- **Детерминизм**: запись — чистое I/O-побочное действие (читает
  `WorldSim::save_snapshot`, общие ручки и cvar'ы, ничего не мутирует);
  `real_level::real_level_autosave_is_a_pure_side_effect` проверяет
  бит-идентичность снапшота `WorldSim` до/после автосейва. Автосейв
  выполняется в потоке приложения (не в фоне), на тик записи тратится
  `save_ms` (см. §10.4: ~2–12 мс).

### 11.5. Консоль и тесты

- Консоль: `saves` (список с `preview:`, унаследованный слот помечен
  `[legacy]`), `saves delete <slot> [own|legacy]` (без источника удаляется
  только своя версия; legacy-only слот → отказ с требованием явного
  источника), `savemenu [on|off|toggle|status]` (панель в UI-пассе; без
  UI-паса — понятная ошибка). `format_save_list` сохранена (старые поля +
  `preview:`).
- Тесты (2026-12-27, `cargo test --offline -p gwe-app -p gwe-ui -p gwe-input`):
  - `gwe-input`: `tests/quick_save_bindings.rs` (2) + lib 27 — F5/F9
    дефолты, отсутствие в `Menu`, `--bind`-перепривязка, roundtrip `controls.ltx`;
  - `gwe-ui`: `save_menu` (3 unit) + `tests/gwe_ui_save_menu.rs` (4) —
    центрирование панели 860×600, все дочерние узлы внутри, высота detail
    150 dp, порядок кнопок, клики Save/Load/Delete/Close, клик по строке
    списка (`RowClicked(1)`), маркеры `[quick]`/`[invalid]`, перекраска
    кнопок в подтверждении;
  - `gwe-app`: `save_app::preview` (3), `save_app::autosave` (2),
    `save_menu_app` (7), `save_ui` (2), `save_app::meta` (2),
    `save_app::tests::container` (+3: `Preview` аддитивен/44A-сейв без
    `Preview` грузится/битый `Preview` отвергается; автосейв пишет `autosave`
    и пропускает busy/без уровня/выкл; `saves delete`) +
    `real_level::real_level_autosave_is_a_pure_side_effect` (слот с превью,
    снапшот до/после бит-идентичен). Итог `gwe-app`: 234 unit (2 ignored —
    `real_level_factory_1000_agents_timing` и др. тяжёлые) + 16 + 4.
  - Проверка старых 44A-слотов: `preview_section_is_optional_and_44a_saves_still_load`
    (файл с удалённой секцией `Preview` грузится `load_slot`, в списке
    `preview = None`).
- 44E (серверная часть) реализован — см. §9 (dedicated `GWESAVE`); сетевое состояние в оконные сейвы `gwe-app` не входило.
  превью-скриншот слота (GPU readback) не делался — только текст; фоновая
  запись/асинхронный fsync не выносились (запись синхронная, ≤12 мс).
