# Сеть GWE: сессия хост/клиент (21C), репликация (22A), игроки (22B), интенты/события (22C), выделенный сервер (23A)

> Актуальная версия протокола — **7**. Сервер и клиент обновляются вместе.
> Разделы 1–15 описывают предыдущие версии протокола.

В v7 при восстановлении сессии сервер добавляет к сообщению `SessionToken` (тег 17)
после `previous_peer` поле `intent_boundary` (u32 LE). Это номер последней обработанной
сервером команды игрока. При отсутствии команд передаётся ноль. Для нового подключения
(`resumed=false`) поле отсутствует. Клиент с сохранённым токеном ждёт подтверждения,
затем продолжает `--net-script` со следующего номера. После u32::MAX идёт 1.
При автоматическом возврате работающего клиента сохраняется его локальный счётчик.
Код, вызывающий `send_intent` напрямую, по-прежнему самостоятельно задаёт номер команды.

Документ описывает сетевой слой приложения `gwe-app` волны 21C: `crates/gwe-app/src/net_app.rs`
(`NetSession`, `NetConfig`, `LevelIdentity`, `level_fingerprint`), флаги CLI `--host` /
`--connect` / `--port` / `--max-clients` / `--name`, прикладной handshake, heartbeat и статус.
Контракт `gwe-net` (типы, сообщения, `PROTOCOL_VERSION`, `Transport`) — волна 21A, UDP-транспорт
`gwe-net-udp` (`UdpTransport`, надёжные/ненадёжные каналы, sequence/ack, фрагментация, таймауты) —
волна 21B. План — `plans/25-network-mp.md` (D27, строка 21C).

## 1. Что умеет волна 21C

- Хост (`--host`): слушает UDP `0.0.0.0:<port>` (`--port` / cvar `net_port`), принимает до
  `--max-clients` (`net_max_clients`, 1..64) клиентов, проходит транспортный handshake 21B,
  проверяет прикладной `ClientHello`, отвечает `ServerWelcome` / `ServerReject`, ведёт список
  клиентов (join/leave), шлёт ping каждые 1 с, печатает статус раз в ~1 с, чисто закрывается
  (`net: listening stopped`).
- Клиент (`--connect <ip:port>`): подключается, шлёт `ClientHello` (протокол, имя уровня, хеши
  `level.geom` / `level.cform` / конфигов, имя игрока), ждёт `ServerWelcome` или `ServerReject`
  (повтор `ClientHello` каждые 500 мс до 10 с), при отказе/таймауте/потере хоста завершает работу
  с понятной ошибкой и ненулевым кодом выхода.
- С волны 22A (раздел 9) хост репликует объекты мира (NPC/сущности) клиентам: `SnapshotDelta`
  с масштабируемыми полями, спавн/деспавн, interest-set и подтверждениями базового тика;
  рукопожатие/пинг/консольная команда `net`/флаги 21C не изменились (`PROTOCOL_VERSION` = 2).
- Без флагов `--host`/`--connect` сессия не создаётся; без подключённых клиентов хост не
  собирает и не рассылает снапшоты (нулевые накладные расходы в одиночной игре).

## 2. Флаги CLI

| флаг | значение | описание |
|---|---|---|
| `--host` | — | слушать UDP-порт и принимать клиентов (listen server) |
| `--connect <ip:port>` | `127.0.0.1:27015` | подключиться к хосту; взаимоисключающе с `--host` (exit 2) |
| `--port N` | 1..65535 (27015) | UDP-порт `--host`, алиас cvar `net_port` (архивный) |
| `--max-clients N` | 1..64 (8) | число слотов клиентов хоста, алиас cvar `net_max_clients` (архивный) |
| `--name <string>` | `player` | имя игрока/хоста в сессии: 1..=32 печатных символа, управляющие символы запрещены (только CLI, без cvar) |

Работают в обычном оконном цикле, в `--headless` (с `--frames N`) и с `--test-scene`
(константный отпечаток `test_scene`, файлы уровня не нужны). `--port`/`--max-clients` сводятся к
cvar'ам `net_port` / `net_max_clients` (архив `appdata/gwe_settings.ltx`; CLI > архив > дефолт).

Примеры:

```text
gwe --root D:\Games\GlobalWarRust --level factory --host --port 27015 --max-clients 4 --name Host
gwe --root D:\Games\GlobalWarRust --level factory --connect 127.0.0.1:27015 --name Client
gwe --root D:\Games\GlobalWarRust --test-scene --host --port 27100 --headless --frames 600
gwe --root D:\Games\GlobalWarRust --test-scene --connect 127.0.0.1:27100 --headless --frames 300
```

## 3. Прикладной handshake

```text
клиент                                          хост
  (транспортный handshake 21B: Connect / ConnectAck / Connected, id пира 1..max_clients)
  ClientHello [PROTOCOL_VERSION, level, configs_hash, geom_hash, cform_hash, name]
                                       ------>  ClientHello::check_against(протокол хоста, отпечаток уровня)
  ServerWelcome [protocol, peer, tick, max_clients, server_name]
                                       <------  успех: peer == id пира, имя хоста, слоты, тик
                                       <------  или ServerReject [code, reason] (после ~300 мс грейса пир отключается)
  Ping / Pong каждые 1 с (RTT)         <---->  Ping / Pong каждые 1 с (RTT)
```

- `ClientHello` и `ServerWelcome`/`ServerReject`/`Disconnect` идут по `Channel::ReliableOrdered`
  (ретраи и порядок — транспорт 21B), `Ping`/`Pong` — по `Channel::Unreliable`.
- Хост проверяет `ClientHello::check_against` в порядке: протокол → имя уровня → `configs_hash`
  → `geom_hash` → `cform_hash`; первый mismatch даёт `ServerReject` с читаемой причиной
  (`level mismatch: client 'labx8', server 'factory'`,
  `level.geom hash mismatch: client 0x..., server 0x...` и т.п.).
- Клиент проверяет в `ServerWelcome` протокол и что `welcome.peer` совпадает с id, назначенным
  транспорту; повторный `ClientHello` (потерянный welcome) хост снова встречает welcome'ом.
- `NetMessage::Disconnect` — чистое отключение (клиент при выходе, хост при остановке); хост
  также видит транспортный `Disconnected { reason }` (таймаут 5 с, лимит ретрансмитов, локальный
  disconnect) и логирует уход клиента.
- Идемпотентность: `ServerReject` держится в списке `rejected` ~300 мс (надёжная ретрансмиссия),
  затем `transport.disconnect(peer)`; пиры, не приславшие `ClientHello` за 10 с, отключаются с
  `net: client handshake timeout (peer N)`.

## 4. Отпечаток уровня

`level_identity(root, level) -> Result<LevelIdentity, String>` (чистая функция, без сети) хеширует
потоково FNV-1a 64 (свой, без новых зависимостей; 64 КиБ буфер, длина файла подмешивается):

| поле | что хешируется под `<root>/gamedata` |
|---|---|
| `geom_hash` | `levels/<level>/level.geom` (сырые байты) |
| `cform_hash` | `levels/<level>/level.cform` (сырые байты) |
| `configs_hash` | `configs_hash = FNV("gwe configs identity v2", manifest_version, manifest_hash, document_hash(level.ltx))` |

`configs_hash` (протокол **v6**, план 95 N3) считается по общему манифесту эффективных игровых
определений (`gwe_configs::manifest::GameManifest`): все нормализованные секции дерева конфигов
после наследования (`configs/system.ltx` + его `#include`, затем групповые каталоги), правила и
версии разрешения классов, поставщики и приоритеты переопределений. Диагностика входных файлов
хранится отдельно и в хеш не входит: правка комментария или перевода (`configs/text/**`) не
меняет манифест и не ломает сессию, а правка `configs/weapons/alt.ltx` (класс секции
`WP_SCOPE` → `II_FOOD`) меняет и манифест, и `configs_hash`. Версия и хеш манифеста также лежат
в `LevelIdentity::{manifest_version, manifest_hash}` и в `WorldDataProfile`. Раскладка сообщений
рукопожатия не менялась, но смысл `configs_hash` изменён в v6: старые пиры v5 отвергаются
явной проверкой версии протокола (`PROTOCOL_VERSION`). `GameDataRoot::manifest()` считает
манифест один раз; `session_map`/`validate_map_identity` переиспользуют его для
идентичности и профиля.

`level_fingerprint(root, level) -> Result<(String name, u64 hash), String>` — обёртка
(имя уровня, combined_hash = FNV(configs_hash ‖ geom_hash ‖ cform_hash ‖ manifest_version ‖
manifest_hash)). Отсутствующий файл — ошибка с полным путём
(`level 'nope': cannot read ...\level.geom: ...`), недопустимое имя уровня
(`..`, `/`, `\`) — `invalid level name`. При старте `--host`/`--connect` без `--test-scene`
отпечаток считается по загруженному уровню (тот же, что выбрал `level::load_with_options`);
ошибка отпечатка = `error: net: ...` и выход с кодом 2. `--test-scene` использует константный
`LevelIdentity::test_scene()` (`test_scene`, фиксированные хеши и манифест) — сеть можно
проверять без ресурсов уровня.

`world_data_profile` (версия профиля `LEVEL_PROFILE_VERSION = 2`) дополнительно хранит
`manifest_version`/`manifest_hash`; `WorldDataProfile::validate_version()` отклоняет чужую
версию профиля или манифеста явным сообщением.

## 5. Логи и статус

События пишутся в stdout и в лог (`log::info!`/`log::error!`):

```text
net: listening on 0.0.0.0:27015 (udp, max clients 4, name 'Host', level 'factory' | configs ... geom ... cform ... combined ...)
net: connecting to 127.0.0.1:27015 (name 'Client', level 'factory' | ...)
net: client 'Client' joined (peer 1)
net: connected (host 'Host', peer 1, RTT 0.08 ms, max clients 4, level 'factory', server tick 42)
net: client 'Client' left (peer 1, client quit)
net: rejected client 'Client' (peer 1): level mismatch: client 'labx8', server 'factory' [LevelMismatch]
net: status host (listening) | peers 1/4 | rtt 0.07 ms | pps tx 2.0 rx 2.0 | drops 0 | bytes tx ... rx ... | level 'factory' | objs 200
net: status client (connected) | peers 1/1 | rtt 0.07 ms | pps tx 2.0 rx 2.0 | drops 0 | bytes tx ... rx ... | level 'factory' | objs 200
net: listening stopped
net: disconnected
```

Ошибки (фатальны для процесса, `fatal: ...`, код выхода 1):

```text
net: handshake rejected: level mismatch: client 'labx8', server 'factory'
net: handshake rejected: level.geom hash mismatch: client 0x..., server 0x...
net: connect failed: no response from 127.0.0.1:27099 (timeout)
net: connect failed: handshake timeout (10 s) - is a matching host running at ...?
net: disconnected: timeout
net: disconnected by host: host shutting down
```

- `net: status ...` печатается раз в ~1 с (и финально при остановке): роль, фаза, уровень,
  пиры joined/max, RTT (EMA по ping/pong, мс; при отсутствии сэмплов — оценка транспорта),
  пакеты/с (tx/rx по дельте счётчиков транспорта), `drops` и байты.
- Консольная команда `net` (`net.status` не отдельная команда: `net` выводит ту же строку
  статуса; без сессии — `net: no session (start with --host or --connect)`). Работает в окне
  и в `--exec "net"`. Поле `objs N` — число реплицируемых объектов (на хосте — объектов в
  последнем опубликованном снапшоте, на клиенте — объектов в реплике).
- Клиент без хоста: транспорт 21B ретраит `Connect` и через 5 с (`timeout_ms`) сообщает
  `connect failed: no response from <addr> (timeout)`. Автоматического переподключения после
  отказа/разрыва нет (сессия завершается; перезапуск — новой сессией).

## 6. Производительность

- Опрос сессии в кадре: `NetSession::poll()` — один неблокирующий проход `UdpTransport::poll`
  (bounded до 1024 датаграмм, при простое — один `recv` с `WouldBlock`), обработка событий,
  таймеры (ping/status/грейс/таймауты). Замер `idle_poll_is_cheap`: **0.34 µs/вызов** (release;
  0.39 µs в dev) на пустом хосте.
- Headless `--test-scene --frames 3000` (release, 1280×720, 3 прогона): без сети avg frame CPU
  0.134–0.146 мс / wall 458–498 мс (6026–6545 FPS), с `--host` без клиентов — 0.137–0.143 мс /
  wall 480–512 мс (5863–6249 FPS). Разница в пределах шума ±0.005 мс/кадр (≈ ±5 µs/кадр по
  wall), т.е. простой сессии в кадре практически не видно.
- Без `--host`/`--connect` сессия не создаётся: накладные расходы нулевые.
- FNV-хеш уровня при старте сессии: `factory` (level.geom 126 МБ + cform 63 МБ + ltx) —
  чтение ~190 МБ, ~0.2–0.4 с до старта окна/цикла (в `--test-scene` не читается).

## 7. Приёмка волны 21C

- `cargo test -p gwe-app --bin gwe`: **226 passed** (13 новых в `net_app::tests`: FNV-векторы,
  детерминизм/ошибки `level_fingerprint`, roundtrip handshake-сообщений и проверки
  протокол/уровень/хеши, валидация имён, loopback хост+клиент join/leave/ping, медленный первый
  poll после `ConnectAck`, отказы по уровню/geom/configs, лимит слотов, таймаут подключения без
  хоста, цена idle-опроса; + 2 в `tests` main.rs: разбор/валидация сетевых флагов и cvar-маппинг,
  выбор отпечатка `start_net_session`); `cargo test -p gwe-net -p gwe-net-udp` зелёные (код
  21B не менялся); `cargo test -p gwe-app` (bin + интеграционные) зелёный.
- `cargo build --release -p gwe-app`.
- Реальные прогоны 2 процессов (release `gwe.exe`, loopback, логи в `scratch/w29_net_*`):
  - `--host --level factory --port 27015 --max-clients 4 --name Host --headless --frames 2000` +
    `--connect 127.0.0.1:27015 --level factory --name Client --headless --frames 900`:
    оба exit 0; хост — `net: listening on 0.0.0.0:27015 ...` (совпавшие отпечатки
    `configs 0x2fbc128e32806830 geom 0xaa6478f2d9e89731 cform 0xd861b4075ac8759c`),
    `net: client 'Client' joined (peer 1)`, статусы `peers 1/4 | pps 8.0/8.0 | drops 0`,
    `net: client 'Client' left (peer 1, client quit)`, `net: listening stopped`; клиент —
    `net: connected (host 'Host', peer 1, RTT 2.00-9.00 ms, max clients 4, level 'factory')`,
    статусы `client (connected) peers 1/1 | rtt 2.27-3.00 ms | drops 0`, `net: disconnected`;
    `--exec net` на хосте печатает строку статуса (`gwe_console`).
  - Отказ по уровню: хост `factory` (`--port 27019 --frames 2000`) + клиент
    `--level labx8 --connect 127.0.0.1:27019 --name LabClient --headless --frames 1500`:
    клиент **exit 1**, лог `net: handshake rejected: level mismatch: client 'labx8', server
    'factory'`, `fatal: net: handshake rejected: ...`; хост — `net: rejected client 'LabClient'
    (peer 1): level mismatch: client 'labx8', server 'factory' [LevelMismatch]`, в peers не попал.
  - Нет хоста: `--test-scene --connect 127.0.0.1:27999 --headless --frames 0` — через ~5 с
    `net: connect failed: no response from 127.0.0.1:27999 (timeout)`, exit 1.
  - `--test-scene` пара (константный отпечаток): хост `--port 27021 --frames 3000`, клиент
    `--frames 1500` — join/leave, exit 0, оба с `level 'test_scene'`.
  - Оконный режим: хост `--test-scene --host --port 27023 --frames 8000 --no-vsync
    --screenshot w29_net_host.png` (1436 FPS) + клиент `--connect 127.0.0.1:27023 --frames 180
    --no-vsync --screenshot w29_net_client.png` (650 FPS) — handshake/join/leave, скриншоты
    сняты (333 995 и 363 742 Б).
- Найденный и исправленный при реальных прогонах дефект: сессия создаётся до инициализации
  рендерера (первый `poll` в цикле кадров на ~1 с позже), и дефолтное время жизни half-open
  записи транспорта (1 с) успевало истечь между `ConnectAck` хоста и подтверждением клиента —
  хост дропал `Connect [id]` и handshake зависал. В `NetSession::start` (хост) поднят
  `TransportConfig::half_open_timeout_ms = 10 000` (`HALF_OPEN_TIMEOUT_MS`); регресс-тест
  `slow_first_poll_after_connect_ack_still_completes`.

## 8. Ограничения волны 21C

- Мир/сущности/игроки не репликуются (волна 22): после handshake идёт только heartbeat и статус.
- Нет выделенного сервера (`--dedicated` — волна 23), LAN-обнаружения, NAT traversal, чата,
  списка игроков в HUD/меню (статус — лог и консоль `net`).
- Хост не является «локальным клиентом» в списке пиров: `peers N/M` считает только удалённых
  клиентов; id хоста — `PeerId::SERVER (0)`.
- Автопереподключения нет; клиент при потере хоста завершается с ошибкой.
- Хеш FNV-1a 64 не криптостойкий (защита от случайного расхождения файлов, не от подмены);
  аутентификации/шифрования нет (LAN-доверие, как в X-Ray).
- Отпечаток читает `level.geom` + `level.cform` + `level.ltx` + `configs/system.ltx` при старте
  сессии: на `factory` это ~190 МБ чтения (~0.2–0.4 с в release); без `--test-scene`.
- Смена `net_port`/`net_max_clients` в рантайме не перезапускает сессию (только старт/рестарт).

## 9. Репликация объектов (волна 22A, D26/D27)

Репликация построена поверх сессии 21C и транспорта 21B; рукопожатие, ping/pong, консольная
команда `net` и флаги `--host`/`--connect`/`--port`/`--max-clients`/`--name` не изменились.
`PROTOCOL_VERSION` поднят с 1 до 2: клиент 21C (protocol 1) получает `ServerReject`
`ProtocolVersion` от нового хоста, как и раньше при несовпадении версий.

### 9.1. Слои и файлы

| слой | файл | содержимое |
|---|---|---|
| контракт | `crates/gwe-net/src/replication.rs` | `SpawnRecord`, `SnapshotAck`, `diff_mask`, `InterestSet`/`InterestConfig`/`InterestDiff` |
| контракт | `crates/gwe-net/src/delta.rs` | `SnapshotDelta::{spawns, despawns}`, применение жизненного цикла в `DeltaReplica::apply` |
| контракт | `crates/gwe-net/src/messages.rs` | `NetMessage::SnapshotAck` (tag 11), `NetMessage::Delta` (tag 7) с жизненным циклом |
| реестр | `crates/gwe-world/src/replication.rs` | `ReplicationRegistry` — `ObjectId ↔ EntityId`, вид (`kind`), спавн/деспавн, детерминированный порядок |
| приложение | `crates/gwe-app/src/net_app/replication.rs` | `HostReplication`, `ClientReplication`, `ReplicationConfig`, `ReplicatedObject`, `objects_from_sim` |
| приложение | `crates/gwe-app/src/net_app.rs` | интеграция в `NetSession`: `replicate_tick`, `replicate_world_sim`, `replicated_*`, `SnapshotAck`/`SnapshotRequest` |
| приложение | `crates/gwe-app/src/main.rs` | вызов `replicate_world_sim` после тика симуляции (headless — каждый кадр, окно — после `sim.advance`) |

### 9.2. Реестр объектов и идентификаторы

- `ObjectId` — `u32` из `gwe-core` (`0`/`0xFFFF`/`0xFFFF_FFFF` недопустимы; `1..=0xFFFE` —
  legacy X-Ray; `0x1_0000..=0xFFFF_FFFE` — динамические).
- `ReplicationRegistry` (обёртка `ObjectTable`) хранит `ObjectId ↔ EntityId`, `kind` (вид
  сущности для клиента) и очереди `pending_spawns`/`pending_despawns`; ids назначает только
  хост (`register_dynamic` — монотонный счётчик без переиспользования; `register_legacy` — для
  объектов из `all.spawn`/`level.spawn` с ремапом коллизий). Клиент ids не придумывает.
- Детерминизм: `HostReplication::replicate` сортирует объекты по `key` (на симуляции —
  индекс агента), поэтому новые объекты регистрируются в порядке возрастания ключа, а все
  списки (`spawns`, `despawns`, `objects`, `object_ids`) идут по возрастанию `ObjectId`.
  Точка наблюдения (тик) на идентификаторы не влияет: первый же опубликованный снапшот
  нумерует агентов `0x1_0000, 0x1_0001, ...` в порядке индексов. Точка `tick = 0`
  зарезервирована как признак полного снапшота (`base_tick == 0`), тик публикации всегда
  `>= 1` (`replicate` поднимает нулевой тик до 1).

### 9.3. Сообщения и снапшоты

| tag | сообщение | направление | канал | назначение |
|---|---|---|---|---|
| 7 | `Delta(SnapshotDelta)` | хост → клиент | `ReliableUnordered` для полного, `Unreliable` для дельты | состояние объектов |
| 8 | `SnapshotRequest { tick }` | клиент → хост | `ReliableUnordered` | «потерял базу, пришли полный снапшот» |
| 11 | `SnapshotAck { tick }` | клиент → хост | `Unreliable` | применённый тик снапшота (база следующей дельты) |

`SnapshotDelta` расширен записями жизненного цикла (в том же пакете, поэтому пакет атомарен
относительно базового тика):

- `spawns: Vec<SpawnRecord>` — `object_id` (varint), `kind` (`u16` LE), полное состояние
  объекта (маска `NetFieldMask::ALL` + поля). При `header.base_tick == 0` это **полный
  снапшот**: реплика клиента заменяется целиком (все объекты interest-set клиента).
- `despawns: Vec<u32>` — id, исчезнувшие с базового тика (вышли из interest-set или удалены
  на хосте).
- `objects: Vec<ObjectDelta>` — маски полей для объектов, присутствующих и в базе, и сейчас.

Порядок кодирования: `tick`, `header` (`base_tick`, `acked_tick`, `ack_bits`), `objects`,
`spawns`, `despawns`. Лимиты декодера: 4096 записей `objects`/`spawns`/`despawns` на дельту,
512 Б на запись объекта; зарезервированные id отвергаются (`InvalidObjectId`).

Маски полей (`NetFieldMask`, байт-маска, порядок записи фиксирован):
`POSITION` (бит 0), `ROTATION` (1), `VELOCITY` (2), `ANIMATION` (3), `HP` (4), `FLAGS` (5).
`diff_mask(base, next)` вычисляется в точности кодека: позиция сравнивается в fixed-point
`1/128 м`, углы — в шагах `u16` на оборот, фаза анимации — в `u16` на `0..=1`, HP — в
`0.1 HP`; скорость сравнивается побитово (`f32`), `anim_clip`/`flags` — точно. Поэтому объект
без изменений и шум меньше шага квантования не отправляются вовсе (пустой снапшот не шлётся),
а повторное кодирование принятой дельты даёт те же байты.

Точность квантования (битовые ширины):

| поле | представление | байт | макс. ошибка |
|---|---|---|---|
| позиция (3 оси) | zigzag varint, fixed-point 1/128 м, ±1024 м | 1–9 | 3.9 мм (полшага) |
| yaw / pitch | `u16` LE, полный оборот = 65 536 шагов | 2 + 2 | 4.79e-5 рад (~0.0027°) |
| скорость (3 оси) | сырой `f32` LE (бит-в-бит) | 12 | 0 |
| `anim_clip` + фаза | `u16` LE + `u16` LE (0..=1, 65 535 шагов) | 2 + 2 | фаза ≤ 1.5e-5 |
| `hp` | varint `u32` в 0.1 HP, насыщение 6553.5 | 1–3 | 0.05 HP |
| `flags` | varint `u32` | 1–5 | 0 |

Запись полного объекта (`ALL`) ≤ 38 Б; типичная дельта движущегося NPC (`POSITION |
ANIMATION`) ≈ 17–19 Б с учётом id/маски/длины.

### 9.4. Базовый тик, подтверждения и ресинк

- Хост хранит кольцо последних `history` (по умолчанию 64 ≈ 3.2 с при 20 Гц) опубликованных
  снапшотов и для каждого клиента: `acked_tick`, множество известных ему id (`acked_ids`),
  историю отправленных (неподтверждённых) снапшотов (до 32).
- Дельта для клиента всегда строится от **подтверждённой** им базы (`acked_tick`), а не от
  предыдущего отправленного пакета:
  - потеря пакета: клиент остаётся на старом тике, следующий снапшот считается от той же базы
    и несёт накопленные изменения (без ресинка);
  - переупорядочивание/дубликат: клиент отбрасывает пакеты с `tick <= replica.tick`, а при
    несовпадении `base_tick` с его тиком повторяет `SnapshotAck` своего тика (хост
    перебазируется) — ресинк не требуется;
  - потерянный `SnapshotAck`: клиент повторяет ack при каждом несовпадении базы; хост
    сдвигает базу, когда ack придёт (или при получении `SnapshotAck` на свой тик);
  - полный снапшот (`base_tick == 0`) отправляется при join, по `SnapshotRequest`
    (`HasFull=false`), а также автоматически, если подтверждённый тик клиента выпал из
    кольца истории;
  - полный снапшот идёт по `ReliableUnordered` (повторяется транспортом, пока не доставлен),
    дельты — по `Unreliable`; клиент игнорирует устаревшие полные снапшоты (`tick <= tick
    реплики`), поэтому порядок каналов не важен.
- `SnapshotRequest` имеет rate-limit: один запрос на попытку ресинка до применения полного
  снапшота.

### 9.5. Interest-set и фильтр секторов

- У каждого клиента свой `InterestSet` (`gwe_net::InterestSet`): центр — позиция наблюдателя
  (`NetSession::set_client_viewer(peer, [x, y, z])`, по умолчанию `[0, 0, 0]`), радиус входа
  250 м и гистерезис 25 м (`InterestConfig::default()`): объект входит при расстоянии
  `<= radius` и выходит только при `> radius + hysteresis`; расстояние трёхмерное.
- Опционально включается фильтр секторов (`ReplicationConfig::with_sectors(true)` +
  `NetSession::set_client_visible_sectors(peer, Some(vec![...]))`): объект проходит, если его
  `ReplicatedObject::sector` (`Option<u32>`, заполняется из
  `SectorGraph::sector_at(position)`) входит в видимые сектора клиента; объекты без сектора
  (как и в портальном куллинге) сохраняются консервативно. `None` или `use_sectors = false`
  отключают фильтр (только радиус).
- Объекты, вышедшие из interest-set, получают `despawn`; повторный вход — `spawn` с полным
  состоянием. Если видимых объектов больше 4096 (`MAX_SPAWNS`), список обрезается по
  возрастанию id (ограничение протокола).

### 9.6. Интеграция в `NetSession` и главный цикл

- Хост: `replicate_world_sim(&WorldSim)` вызывается из `main.rs` после тика симуляции
  (headless — после `rt.tick_once()`, окно — после `rt.advance(dt)`), публикует не чаще 20 Гц
  (`ReplicationConfig::snapshot_hz`, по умолчанию 20; между публикациями — мгновенный выход,
  при 0 клиентов — выход без сбора объектов). `replicate_tick(tick, &[ReplicatedObject])` —
  ручная публикация без таймера (тесты/бенчмарки).
- `objects_from_sim(&WorldSim)`: один объект `KIND_NPC = 1` на агента (`key` = индекс агента);
  позиция/скорость — из ECS-компонентов, `yaw` — направление горизонтальной скорости, `pitch=0`,
  `anim_clip`: 0 — стоит, 1 — идёт (< 4 м/с), 2 — бежит, `anim_phase =
  fract((x + z) * 0.125)`, `hp` — `agent_hp`, `flags`: бит 0 `FLAG_ALIVE`, бит 1 `FLAG_MOVING`,
  биты 8+ — команда (`agent_team`).
- Клиент: `handle_client_data` применяет `NetMessage::Delta` к `ClientReplication`
  (`DeltaReplica` + виды объектов), отправляет `SnapshotAck` (Unreliable) после каждого
  применённого снапшота и `SnapshotRequest` (ReliableUnordered) при отсутствии базы.
  Доступ к реплике: `NetSession::replicated_count()`, `replicated_object(id)`,
  `replicated_objects()`, `replicated_tick()`, `client_replication_stats()`,
  `host_replication_stats()`.
- Хост: `handle_host_data` обрабатывает `SnapshotAck` (сдвиг базы) и `SnapshotRequest`
  (принудительный полный снапшот); join/leave клиента создают/удаляют его состояние.
- Строка статуса `net: status ...` дополнена `| objs N` (хост — объектов в последнем
  снапшоте, клиент — объектов в реплике).

### 9.7. Флаги, cvar'ы и конфигурация

Новых CLI-флагов и cvar'ов нет (флаги 21C не менялись). Настройки репликации —
`ReplicationConfig` (константы по умолчанию): `snapshot_hz = 20`,
`history = 64` снапшота, `interest = InterestConfig { radius: 250 м, hysteresis: 25 м,
use_sectors: false }`; в коде доступны `NetSession::start_with_replication`,
`NetSession::host_with_replication`, `NetSession::client_with_replication`,
`NetSession::replication_config()`. Протокол несовместим с 21C (version 2).

### 9.8. Тесты и замеры

- `cargo test -p gwe-net --lib`: 69 тестов (в т.ч. `replication::tests`: roundtrip
  `SpawnRecord`/`SnapshotAck` через конверт, отклонение зарезервированных id/масок,
  `diff_mask` на квантованных состояниях и по полям, интерес с гистерезисом, независимость от
  порядка кандидатов/NaN, фильтр секторов и его выключение), doctest 1.
- `cargo test -p gwe-net-udp`: 39 юнит-тестов + 35 интеграционных + doctest 1 — зелёные
  (транспорт 21B не менялся).
- `cargo test -p gwe-world --lib`: 50 тестов (в т.ч. `replication::tests`: детерминизм ids и
  независимость от тика, неубывание/непереиспользование ids, legacy-коллизии, сортировка
  lifecycle-очередей и отмена необъявленного spawn, очистка/счётчик).
- `cargo test -p gwe-app --bin gwe`: 264 passed, 2 ignored (включая `net_app::tests` 21C —
  handshake/join/leave/ping/отказы/таймауты — и `net_app::replication::tests`: полный
  снапшот + ack-база + пропуск пустых, потеря дельты и потерянный ack, ресинк по
  `SnapshotRequest` и вытеснение базы из кольца, interest-set с гистерезисом и секторами,
  точность квантования и бит-в-бит перекодирование, детерминированные host-id и despawn при
  удалении, 200 агентов, два loopback-теста на реальном UDP-транспорте).
- Замер (`loopback_two_clients_200_npcs_bandwidth_and_cpu`, 2 клиента на 127.0.0.1, 200 NPC
  движутся, 30 публикаций с шагом 50 мс = 20 Гц за 1.50 с, test-профиль opt-level 1/2):
  - трафик на клиента: **43.6 КБ/с** (67 023 Б за 1.50 с; 99 датаграмм на клиента ≈ 66
    датаграмм/с; полный снапшот 1 на клиента + 29 дельт; всего tx 134 046 Б на двоих);
  - CPU хоста на репликацию: **~290–330 мкс на публикацию** (≈ 97–111 мкс на тик симуляции
    60 Гц) — сбор 200 объектов, interest, diff_mask, кодирование и постановка в транспорт;
  - записи: 400 spawn-записей (2×200 полный снапшот), 11 600 изменённых записей (58 дельт ×
    200 объектов), 60 отправленных снапшотов (full 2, дельт 58).
  - Сходимость: оба клиента получили все 200 объектов, ошибка позиции ≤ 3.9 мм + 0.01 м
    (проверено по всем объектам).

### 9.9. Ограничения волны 22A

- Позиция наблюдателя для interest-set на хосте пока задаётся только через
  `set_client_viewer` (по умолчанию `[0, 0, 0]`); серверных позиций игроков ещё нет — их
  подключит волна 22B (ввод/предсказание игрока).
- Фильтр секторов реализован и покрыт тестами, но в главном цикле `sector`/видимые сектора
  пока не заполняются из `SectorGraph`/портального куллера (объекты идут с `sector = None`,
  `use_sectors = false`).
- Клиентская реплика доступна через API `NetSession::replicated_*`, но рендер/`sim_view` её
  ещё не рисуют (отображение чужих NPC/игроков — волна 22B).
- Полный снапшот повторяется каждую публикацию, пока клиент не подтвердит тик (при RTT
  > 50 мс возможны 2–3 полных снапшота подряд); на 200 объектах это ~7–8 КБ на снапшот.
- Дельта шлёт `POSITION | ANIMATION` на каждый движущийся объект (без прореживания и
  приоритизации); приоритизация/бюджеты — волна 23B. Лимит 4096 объектов на клиента
  (`MAX_SPAWNS`), больше — детерминированная обрезка по возрастанию id.
- `SnapshotAck`/дельты идут по `Unreliable`: при экстремальных потерях (близких к 100 %)
  клиент не получит состояние до восстановления канала; полный снапшот (ReliableUnordered)
  доставляется, пока жив пир.
- Замеры сняты в test-профиле; release-прогон `gwe.exe` (2 процесса на localhost) в этой
  волне не выполнялся (параллельные правки других агентов в `player.rs` временно ломали
  сборку `gwe-app`); в 21C release-прогоны уже проверяли нулевые накладные расходы без сети.
- Хост не хранит per-client состояние между реконнектами: переподключившийся пир получает
  новый `PeerId` и полный снапшот с теми же `ObjectId` (ids не переиспользуются в рамках
  сессии хоста).

## 10. Игроки: предсказание, реконсиляция, интерполяция (волна 22B)

### 10.1. Протокол v3: ввод и состояние игроков

- `PROTOCOL_VERSION` поднят до **3** (несовместимо с 22A/21C): `ClientHello`/`ServerWelcome`/конверт
  проверяют версию как раньше, старый пир получает `ServerReject(ProtocolVersion)`.
- `InputCommand` (tag 6, `InputPacket`): `tick`, `seq`, `axes[2]` (forward/right, `u16` -1..1),
  `yaw`/`pitch` (`u16` на оборот), `buttons: u32`, и **байт флагов** `jump | run | sprint`
  (биты 0..2; зарезервированные биты отклоняются `NetError::InvalidInputFlags`).
  `InputCommand::sanitized()` приводит `NaN`/выход за диапазон к домену; `command_from_input` в
  `gwe-app` квантует оси/углы ровно до проводной точности, чтобы локальное предсказание
  применяло те же значения, что декодирует сервер.
- Избыточность ввода: `MAX_INPUT_COMMANDS = 32` (было 8) — клиент кладёт в `InputPacket`
  последние до 32 неподтверждённых команд (старые первыми, новые последними).
- Новое сообщение tag **12** `PlayerStates(PlayerStatesPacket { tick, states: Vec<PlayerState> })`
  (сервер -> клиент, `Unreliable`, 30 Гц + немедленно при join/leave): полный список игроков
  (`PeerId::SERVER` — игрок-хост, `1..=0xFFFE` — клиенты), отсортирован по peer.
  `PlayerState`: `peer: PeerId`, `acked_seq: u32` (последний применённый сервером `seq` ввода),
  `position` (кодек позиции 1/128 м, ошибка ≤ 3.9 мм), `velocity` (`[hv.x, vertical, hv.z]`,
  3×f32), `yaw`/`pitch` (`u16`), `grounded: bool`, `flags: u32` (бит 0 `PLAYER_FLAG_ALIVE`, бит 1
  `PLAYER_FLAG_GROUNDED`).
- Валидация декодера: `MAX_PLAYER_STATES = 65`, запрещённый `PeerId::NONE`/`0xFFFF`
  (`InvalidPeerId`), дубликаты пиров (`DuplicatePlayerPeer`), лимиты длины/количества
  (`CountLimit`/`UnexpectedEof`), обрезанные пакеты отклоняются без паник.
- Каналы/каденция: `Input` — клиент -> сервер, `Unreliable`, на каждом фиксированном шаге 60 Гц
  (и повтор каждые 50 мс, пока есть неподтверждённые команды); `PlayerStates` — сервер ->
  клиент, `Unreliable`, каждые 2 серверных тика (30 Гц).

### 10.2. Серверная симуляция игроков (`net_app/players.rs::ServerPlayers`)

- `ServerPlayers::load(root, level, cfg, focus, water)` грузит `level.cform` тем же загрузчиком,
  что и игрок (`player::load_level_physics_with_foliage`, `ControllerMode::Full`), и держит один
  `PlayerSystem` на каждого подключённого клиента (спавн в `focus`; телесная капсула + KCC).
- Игрок-хост: отдельный серверный контроллер не создаётся — локальный `PlayerSystem` хоста
  (`--play`) исполняется в главном цикле, а его состояние каждый кадр кладётся в
  `ServerPlayers::set_host_state` и публикуется как `PeerId::SERVER` (если у хоста нет
  `--play`/игрока, серверная запись хоста отсутствует — хост-наблюдатель).
- `InputPacket` от клиента: `handle_input` санитизирует команды, отбрасывает `seq <= последнего
  принятого` (дубли/повторы из избыточности), ограничивает очередь `MAX_INPUT_QUEUE = 64`
  (при переполнении отбрасывается самая старая неприменённая), счётчики
  `inputs_received/accepted/stale/dropped/applied`.
- Серверный тик 60 Гц (`ServerPlayers::step`, в `NetSession::poll` — аккумулятор реального
  времени с ограничением 4 тиков за `poll`): каждый пир с непустой очередью потребляет **ровно
  одну** команду и делает один шаг контроллера (`yaw`/`pitch` из команды, `dt = 1/60`, скорость
  и оси ограничены доменом). Если очередь пуста, сервер до трёх тиков удерживает оси
  движения, затем подаёт нейтральный ввод. Гравитация и торможение продолжают действовать.
  Для неподвижного игрока на земле без отложенного ввода расчёт можно пропустить.
  `acked_seq` равен номеру последней успешно применённой команды.
- Начиная с четырёх игроков в `ServerPlayers` сервер собирает запросы в порядке `PeerId`.
  Rapier рассчитывает перемещения на общем состоянии коллизий, после чего сервер применяет
  результаты и подтверждает команды в исходном порядке. До четырёх игроков шаги идут по одному.
  Сравнение режимов покрывает тест `batched_server_moves_match_serial_commands_gaps_and_rejoins`.
- `PlayerStates` рассылается всем присоединённым клиентам каждые 2 тика (30 Гц), а также сразу
  при join/leave (новый пир получает начальное состояние `acked_seq = 0`). Заодно
  `set_client_viewer(peer, position)` переводит interest-set клиента на его позицию игрока.
- `ServerPlayers::handle_input` уведомляет `NetMessage::Input` в `handle_host_data`; при
  `ClientHello` (join) создаётся пир (`add_peer`), при `Disconnect`/обрыве — удаляется
  (`remove_peer`, деспавн уходит клиентам следующим `PlayerStates`).
- Стоимость: ~40 мкс на тик симуляции для 2 пиров (см. 10.7), счётчики в `status_line`.

### 10.3. Клиентское предсказание и реконсиляция (`ClientPredictor`)

- Активируется при `--connect` после `configure_players` (клиент) и первого `PlayerStates` для
  своего пира (`try_sync`): капсула восстанавливается в авторитетную позицию
  (`PlayerSystem::restore_state`), после чего клиент предсказывает сам. До синхронизации и без
  сети (`--connect` не задан / ещё не `Connected`) главный цикл зовёт обычный
  `PlayerSystem::apply_frame` — поведение одиночной игры не меняется.
- На каждом фиксированном шаге 60 Гц (свой `FixedClock`, тот же latch прыжка, что у
  `apply_frame`) генерируется `InputCommand` с монотонным `seq` (с 1), квантованными
  осями/углами, `run/sprint/jump`; команда сразу применяется локально (предсказание) и
  хранится в `pending` (до 256; последние 32 уходят в `InputPacket`).
- При `PlayerStates` для своего пира (`acked_seq = k`): команды `<= k` удаляются из `pending`;
  сравнивается позиция из истории предсказания на `seq = k` (с учётом остаточного
  `correction`) с авторитетной позицией:
  - горизонтальная/вертикальная ошибка `<= PREDICT_IGNORE_M = 0.05 м` — игнорируется
    (квантование позиции на проводе ≤ 3.9 мм, обычные ack не корректируются);
  - `0.05..1.5 м` (горизонталь) — **плавная коррекция**: остаток добавляется в
    `correction` и в каждый шаг вдвигается в капсулу через `PlayerSystem::nudge_position`
    (экспоненциальное затухание `CORRECTION_RATE = 8/с`, скорость ≤ `CORRECTION_MAX_SPEED =
    4 м/с`, полное схождение ~0.4–0.5 с); локальный ввод продолжает работать, сравнение идёт
    против `записанная позиция + остаток`, поэтому один и тот же остаток не корректируется
    повторно (без осцилляции);
  - `> PREDICT_SNAP_M = 1.5 м` по горизонтали или `> PREDICT_SNAP_HALF_M = 0.6 м` по вертикали
    — **снап**: восстановление авторитетного состояния и реплей всех `pending`-команд
    (`> k`) тем же контроллером (`replay_steps`), остаток сбрасывается.
- Отправка ввода: `InputPacket` (Unreliable) при появлении новых команд (каждый шаг) и повтор
  каждые `INPUT_RESEND_MS = 50 мс`, пока `pending` не пуст; при потере пакетов избыточность
  32 команд восстанавливает пропущенные `seq` (сервер дедуплицирует).
- Счётчики `PredictorStats`: `commands_generated`, `input_packets`, `commands_sent`,
  `acks_received`, `ignored`, `smoothed`, `snapped`, `last_error_m`/`max_error_m`/
  `max_vertical_error_m`, `pending`, `replay_steps`, `reconcile_seconds`/`avg_reconcile_us()`.
  В `net: status` клиента добавлено: `players N remote | local seq K pending P | err E m |
  corr S ign I snap N`.

### 10.4. Интерполяция и экстраполяция чужих игроков (`RemotePlayers`)

- На каждого чужого пира — буфер из `REMOTE_SAMPLES = 3` сэмплов `(at_ms, PlayerState)`;
  `PlayerStates` — полный список, поэтому появление пира = spawn, отсутствие в более новом
  пакете = despawn; пакеты с `tick <= последнего` игнорируются; свой пир и `PeerId::NONE`
  пропускаются.
- Сэмплирование на `render_time = now_ms - INTERP_DELAY_MS (100 мс)`: между двумя соседними
  сэмплами — линейная интерполяция позиции/скорости/`pitch` и кратчайшая интерполяция `yaw`
  (через шов ±π); если `render_time` старше нового сэмпла — экстраполяция по скорости,
  ограниченная `MAX_EXTRAPOLATION_MS = 250 мс` и скоростью `EXTRAP_MAX_SPEED = 12 м/с`
  (позиция зажимается, а не улетает); если раньше первого сэмпла — держится первый.
  `RemotePlayerView`: `peer`, `position` (ноги), `velocity`, `yaw`, `pitch`, `grounded`,
  `flags`, `extrapolated_ms`, `newest_age_ms`, `is_extrapolated()`, `model_yaw()` (= `yaw + π`,
  модель смотрит вдоль +Z), `speed()`, `actor_view()`.
- API/статус: `NetSession::remote_views(now_ms)`, `remote_actors(now_ms)`,
  `remote_players()` (`len`, `contains`, `peers`, `spawned_total`, `despawned_total`,
  `buffered_samples`, `last_tick`), `session_ms()`. В лог пишутся `net: player N spawned/despawned`.

### 10.5. Отображение чужих игроков

- `SimNpcView::update_with_remote(dt, Some(sim)|None, &[RemoteActorView], cull, renderer)` —
  аддитивный путь поверх существующего `SimNpcView::update`: чужие игроки добавляются как
  дополнительные скелетные акторы (индексы после агентов симуляции), проходят тот же
  distance/frustum-cull, state machine анимаций (idle/walk/run/aim/dead) и общий skinned-batch;
  `RemoteActorView { feet, yaw (model_yaw), speed, alive }`. `update()` остался прежним и
  делегирует в `update_with_remote(..., Some(sim), &[], ...)`.
- Главный цикл: для `--connect` клиента `sim_view` создаётся и без `--sim`
  (`sim.is_some() || cfg.net_connect.is_some()`), в оконном цикле вызывается
  `update_with_remote` с `net.remote_actors(session_ms())` (при `--sim` — вместе с NPC
  симуляции, без `--sim` — только чужие игроки); в headless рендера нет, доступны
  `remote_views/remote_actors` и статус.

### 10.6. Флаги и интеграция

- `--net-auto-move` (новый, только для автоматизации прогонов/тестов): синтетический ввод
  (бег вперёд, периодический стрейф, прыжок раз в 3 с через `net_auto_input`) и пейсинг
  headless-цикла 60 Гц; в оконном режиме снимает паузу по захвату курсора. Без флага
  поведение не меняется.
- `NetSession::configure_players(root, level, cfg, focus, water)` вызывается в `main.rs` после
  старта сессии при загруженном уровне (`level.cform`): хост грузит `ServerPlayers`, клиент
  создаёт `ClientPredictor`. Без уровня (например `--test-scene`) слой игроков отключён (в лог —
  `net: player layer disabled`). Тестовые хелперы: `install_server_players`,
  `enable_client_predictor`, `host_step_players(ticks)` (детерминированный шаг без таймера).
- `step_local_player(input, frame_dt, paused, player, shared)`: хост — обычный
  `apply_frame` + публикация состояния хоста; клиент — предсказание/реконсиляция/отправка
  ввода; вне соединения/до синка — ровно `apply_frame` (оффлайн-парность).
- `net: status`: хост — `| players N simulated [+ host] | player ticks T | state tx B`;
  клиент — `| players N remote | local seq K pending P | err E m | corr S ign I snap N`.
- Статус-строка/логи: `net: player N spawned/despawned`, `net: disconnected`.

### 10.7. Тесты и замеры волны 22B

- `cargo test -p gwe-net` — **71** юнит-тест + doctest: v3-конверт, `InputCommand` с флагами
  `jump/run/sprint` (зарезервированные биты -> `InvalidInputFlags`, обрезка -> `UnexpectedEof`),
  избыточность 32 команды, `PlayerStates` roundtrip/квантование позиции/углов, отказ
  `PeerId::NONE`, дубликатов (`DuplicatePlayerPeer`), лимит 65 (`CountLimit`), `sanitized` для
  NaN/∞; прежние 22A/21C тесты зелёные.
- `cargo test -p gwe-net-udp` — 39 юнит + 35 интеграционных + doctest: зелёные (транспорт не
  менялся). `cargo test -p gwe-world` — 50 юнит + 2 интеграционных: зелёные.
- `cargo test -p gwe-app` — **282 passed, 3 ignored** (+16 `console_app_tests`, +4
  `log_capture_tests`), в т.ч. 8 новых в `net_app::players::tests`:
  - сервер: одна команда за тик, дедуп `seq`, граница очереди 64, санитизация, неизвестный пир,
    `PlayerState` хоста в пакете, despawn при выходе; прыжок даёт вертикальную скорость, апекс
    > 0.5 м и приземление;
  - предсказание при 25 % потерь пакетов в обе стороны и задержке 90/110 мс (900 тиков, прогулка/
    бег/стрейф/прыжки/простой, кодеки на каждом пакете): `pending ≤ 32`, 0 снапов,
    `max_error ≤ 0.05 м`, финальное схождение после дрейн-фазы ≤ 0.01 м;
  - пороги реконсиляции: 2 см — ignored (pending prune, игрок продолжает идти), 0.5 м — smooth
    (остаток > 0.2 м, затухает до 0, финал совпадает с эталоном + 0.5 м в пределах 6 см, без
    снапов), 3 м — snap (`replay_steps = 30`, позиция = эталон + 3 м в пределах 15 см,
    движение продолжается);
  - парность с оффлайном: несinxронизированный предсказатель ничего не двигает; 240 кадров
    `step_frame` vs `apply_frame` (ходьба/бег/стрейф/прыжок/простой) — расхождение ≤ 0.02 м;
  - удалённые игроки: интерполяция по времени (100 мс задержки), шов yaw ±π, экстраполяция
    50/250 мс, зажим скорости 12 м/с, spawn/despawn, игнор устаревших тиков, буфер ≤ 3;
  - реальный UDP loopback (хост + 2 клиента, порт 0, `install_server_players` на плоском
    полигоне): оба клиента двигаются, сервер применяет > 150 команд каждому, 0 снапов,
    `max_error ≤ 0.06 м`, оба видят друг друга, после выхода B — despawn на A и на сервере.
- Замер loopback-теста (2 клиента, 240 тиков + drain, 0.16 с, test-профиль): tx хоста 58 860 Б
  (rx 31 048 Б) ≈ **340–356 КБ/с** суммарно (58 860 Б за 0.16–0.17 с) (включая ping/pong и статусы); серверные тики игроков —
  **40.1 мкс/тик** в среднем (worst 142.9 мкс); у A/B по 300 ack: 299 ignored, 0 smooth, 0 snap,
  ошибка 0.005/0.006 м, пройдено 27.63/27.46 м; реконсиляция ~0.06–0.07 мкс/ack (обычно ack ниже
  порога).
- Реальный прогон (debug `gwe.exe`, хост + 2 клиента на localhost, `factory`, `--headless
  --play --net-auto-move`, 700 кадров клиентов): хост 60 Гц тиков игроков (≈60/с) и 30 Гц
  `PlayerStates`; на клиента ~91 пакет/с tx/rx, трафик ≈ 6 КБ/с tx и ≈ 8 КБ/с rx (включая
  ping/статусы); `local seq 698`, `pending 1–2`, ошибка 0.00–0.05 м, `corr 41 ign 315 snap 0`
  (у второго клиента `corr 57 ign 298 snap 0`), пройдено 16.21 м; 0 снапов/сбросов.
- Оконный клиент (`--connect`, `--screenshot`, 1280×720, `factory`, 260 кадров): в консоли
  `sim npcs: 2 of 2 rendered actors inside the Primary frustum cone` (2 чужих игрока — хост и
  второй клиент), `sim npc anim states (frame 120): 2 rendered of 2 agents | states [idle=1
  run=1]`, скриншот сохранён (`screenshot saved`, 1 468 532 Б, 1280×720, 90 219 цветов), кадр
  311 FPS.

### 10.8. Ограничения волны 22B

- Предсказание и реконсиляция работают только для локального движения; стрельба/урон/предметы
  (интенты) — волна 22C. NPC на клиенте пока не ведутся из реплики 22A (только игроки
  рендерятся через `RemoteActors`); interest-set клиента переведён на позицию его игрока, но
  NPC-реплика в `sim_view` не подключена — 22C/23.
- Серверный пир без новых команд замирает (не гравитирует в простое) — детерминизм важнее
  «живого» простоя; клиент всё равно шлёт команды каждый шаг, пока подключён и не на паузе
  (на паузе `step_local_player` не генерирует команды, повтор pending идёт только при вызове
  `input_packet`).
- При 100 % потерь пакетов дольше, чем покрывает 32-командная избыточность (~0.5 с), сервер
  пропускает потерянные `seq` и применяет более новые; расхождение исправляется плавной
  коррекцией или снапом после восстановления связи.
- Хост-игрок без `--play` отсутствует в списке игроков (хост-наблюдатель); для видимого
  хост-игрока нужен `--play` (в headless-прогоне — вместе с `--net-auto-move`).
- Прыжковый буфер (`jump_buffer`) не входит в `PlayerState`: при снапе с отложенным прыжком
  (нажатие в воздухе перед приземлением) возможна потеря буфера до 0.15 с; обычные ack ниже
  порога его не затрагивают.
- Реальные замеры сняты в debug-профиле на `factory` (headless/окно); release-прогон и
  профилирование CPU сервера под 8–16 клиентами — волна 23B.

## 11. Интенты, события, урон/предметы и Lua-API сети (волна 22C)

Волна 22C добавляет поверх 21C/22A/22B авторитетные игровые действия клиентов, рассылку
событий мира (урон, смерть, подбор, звук, анимация), серверный учёт предметов и Lua-API
`gwe.net.*`. Транспорт (`gwe-net-udp`) не менялся: всё идёт по существующим каналам
(надёжный упорядоченный / ненадёжный упорядоченный), поэтому потери и реордер лечатся
штатными ретрансмиссиями, а дубликаты отсекаются транспортом и `seq` сервера.

### 11.1. Протокол v4: сообщения 13/14/15

`PROTOCOL_VERSION` поднят с 3 до **4**. Рукопожатие не изменилось: хост с v4 отвергает
клиента v3 `ServerReject(ProtocolVersion)`, и наоборот.

| Тег | Сообщение | Направление / канал | Полезная нагрузка |
|---|---|---|---|
| 13 | `Intent(IntentPacket)` | клиент → сервер, `ReliableOrdered` | `tick varint u64`, `seq varint u32`, `kind u8`; `Fire`: `target varint u32`, `yaw angle u16`, `pitch angle u16`; `Reload`: пусто; `Interact`: `target`, `context u8`; `Use`/`Pickup`: `target` |
| 14 | `GameEvents(GameEventPacket)` | сервер → клиенты, `ReliableOrdered` | `tick varint u64`, `count varint u32` (≤ 32), затем события: `damage` (target, amount f32, source u16), `death` (target, killer u16, killer_object), `item_picked` (item, peer u16, section ≤ 96 байт), `sound` (source, kind u8, position 3×f32, radius f32), `anim_event` (object, clip u16, phase 0..1) |
| 15 | `IntentReject(IntentReject)` | сервер → клиент, `ReliableUnordered` | `seq varint u32`, `kind u8`, `code u8`, `reason` (строка ≤ 128 байт) |

Коды отказа `IntentRejectCode`: `1 UnknownPeer`, `2 RateLimited`, `3 Cooldown`,
`4 OutOfRange`, `5 Blocked`, `6 NoTarget`, `7 UnknownTarget`, `8 NotOwner`,
`9 Unavailable`, `10 Invalid`, `11 Duplicate`.

RPC (`gwe.net.rpc`) использует существующий тег 9 `RpcCall`, но его `args` теперь несут
позиционный payload: `count varint` (≤ 8), затем значения `tag u8`:
`1 string` (varint длина ≤ 256, UTF-8), `2 number` (f64 LE, конечное), `3 bool` (0/1).
Имя RPC — `1..=64` байт из `[A-Za-z0-9_.:-]`; хвостовые байты запрещены.
Лимиты: `MAX_RPC_NAME_BYTES 64`, `MAX_RPC_STRING_BYTES 256`, `MAX_RPC_PAYLOAD_ARGS 8`.

Валидация декодера: неизвестная версия/тег, обрезанный пакет, хвост, неизвестный вид
интента/события/контекста, NaN/∞ в полях, нулевые/зарезервированные id, слишком длинные
строки и счётчики больше лимита отклоняются `NetError` без паники и без аллокаций по
заявленному счётчику (fuzz-тест по тегам 13/14/15, 2048 итераций).

### 11.2. Интенты и серверная власть (`net_app/intents.rs`)

Константы власти: `FIRE_COOLDOWN_MS 250`, `RELOAD_TIME_MS 2000`, `MAX_AMMO 30`,
`NET_SHOT_DAMAGE 20`, `MAX_FIRE_RANGE 120` м, `MAX_INTERACT_RANGE 4` м,
`MAX_USE_RANGE 3` м, `MAX_PICKUP_RANGE 4` м, токены `10` (burst) и `10/с`,
`MAX_PENDING_INTENTS 64`, `ITEM_KEY_BASE 1_000_000`, `MAX_EVENTS_PER_PACKET 32`,
`MAX_EVENT_QUEUE 256`.

Порядок проверки одного интента в `ServerAuthority::handle_intent`: (1) пир — только
подключённый клиент (`UnknownPeer` для чужого/неизвестного/`SERVER`/`NONE`); (2) строго
возрастающий `seq` на пира (`Duplicate` при повторе/устаревшем); (3) токен-бакет
(`RateLimited`); (4) `Intent::validate` (`Invalid`); (5) проверки вида. Отказ не меняет
мир, боезапас, предмет и не применяет урон — двигаются только `seq`/токены.

| Интент | Проверки | Принятое действие |
|---|---|---|
| `Reload` | жив, вооружён, не перезаряжается, патронов < 30 | таймер 2 с; по истечении магазин = 30 |
| `Fire` | жив, вооружён, не перезаряжается, патронов > 0, кулдаун 250 мс; при `target != 0`: это NPC, жив, ≤ 120 м, есть линия видимости (`WorldSim::net_line_of_sight`), агент есть в мире | −1 патрон; 20 урона через `WorldSim::apply_net_damage` (летальный => `Death`); события `Damage`, `Death` (при убийстве), `Sound` (выстрел, в т.ч. для выстрела без цели) |
| `Interact` | контекст `dialog`/`trade` — только владелец-хост (`NotOwner` для клиентов); цель существует; ≤ 4 м | `AnimEvent` (clip 1) |
| `Use` | цель существует; ≤ 3 м | `AnimEvent` (clip 2) |
| `Pickup` | цель — существующий неподобранный предмет; ≤ 4 м | предмет помечается взятым (`taken_by`), кладётся в инвентарь пира, `ItemPicked`; из репликации предмет исчезает (despawn), статические визуалы возвращаются хосту для скрытия |

Гонки и идемпотентность:

- интенты одного `poll` складываются в `pending_intents` (≤ 64; переполнение —
  `IntentReject(RateLimited, "intent queue full ...")`), затем один `service_world`
  применяет их последовательно: при одновременном `Pickup` одного предмета побеждает
  первый, второй получает `Unavailable` с причиной `already picked up by peer N`;
  при одновременном летальном выстреле двух клиентов первый убивает NPC, второй
  получает `Unavailable ("not alive")`; смерть применяется ровно один раз;
- повтор `seq` (реплей после потерь/дубль) отсекается `Duplicate` до действия:
  урон, патроны и инвентарь не дублируются;
- реальный прогон: headless-хост без ограничения FPS крутит симуляцию быстрее реального
  времени, поэтому боевая регенерация NPC (`8 HP/с` сим-времени) успевает восстанавливать
  урон между редкими выстрелами; окно/скрипт с интервалом 260 мс или два клиента
  компенсируют (см. §11.6–11.7) — это поведение боя `WorldSim`, а не авторитета интентов.

Лог отказов: `net: rejected '<kind>' intent seq N from peer P: <reason> [<code>]`,
не чаще 1 строки в секунду на пару (пир, код); остальные — `debug`. Клиент получает
`IntentReject` (адресно), пишет warn `net: intent '<kind>' seq N rejected by host: ...`
и учитывает отказ в `ClientEventStats` (`rejects`, `last_reject_reason`).

### 11.3. Авторитетные события и предметы

`handle_host_event` / `handle_host_data` при joined/left клиента заводят/снимают пира в
`ServerAuthority` (`peer_joined`, `peer_left`), снимают его интенты из очереди и
`rtt_last_ms`. Исходящие события копятся в `EventQueue` (256, при переполнении
отбрасывается самое старое с учётом `dropped`) и рассылаются всем клиентам пачками
до 32 событий в `GameEvents` на `ReliableOrdered` (при пустом списке клиентов очередь
очищается). На клиенте `handle_client_game_events` применяет события к реплике
(`DeltaReplica::apply_damage`, `mark_dead`, `remove_object`; неизвестная цель —
`unknown_target`) и кладёт именованные события в Lua-мост.

Предметы: `ServerItems` (`configure_items` из `ItemsApp::world()` + `visuals_for_spawn`,
либо `add_item`/`--net-demo-item`) реплицируются как объекты вида `KIND_ITEM = 2` с
ключом `ITEM_KEY_BASE + spawn_id`; `authority.replicated_objects()` дописывается к
снапшотам `replicate_world_sim`. Взят взятый предмет из репликации удаляется
(despawn по 22A), клиент дополнительно убирает его сразу по `ItemPicked`; хост скрывает
его статические визуалы по `service_world(...) -> Vec<u32>`. Инвентарь пира
(`peer_inventory`) очищается при выходе пира, сам предмет остаётся `taken_by`.

### 11.4. Lua API `gwe.net`, образец `mp_demo`, HUD и флаги

Модуль `gwe-lua-api/src/net.rs` (`SharedNet`, `NetPumpReport`) и мост в `LuaApi`:

- `gwe.net.is_server()`, `is_client()`, `local_peer()`, `peers()`, `stats()`;
- `gwe.net.rpc(name, ...)`, `gwe.net.rpc_to(peer, name, ...)`;
- `gwe.net.on_rpc(name, fn)` / `off_rpc(name[, fn])` / `rpc_handlers(name)`;
- лимиты `MAX_ARGS=8`, `MAX_STRING_BYTES=256`, `MAX_NAME_BYTES=64`;
- события через `gwe.events.on`: `net_damage`, `net_death`, `net_item_picked`,
  `net_sound`, `net_anim_event`, `net_intent_rejected` (поля — в `docs/lua_api.md`
  и `docs/lua_api.en.md`, раздел «`gwe.net` — сеть / network»);
- без сессии таблица существует: `is_server()/is_client() == false`, `local_peer() == nil`,
  `peers() == {}`, `rpc/rpc_to` возвращают `nil, "no active network session"`.

Очереди моста ограничены: 64 исходящих RPC, 128 входящих RPC, 256 именованных событий;
переполнение отбрасывает самый старый элемент и учитывается в `stats()`
(`rpc_dropped`, `events_dropped`). Вызовы из Lua в сессию забирает `NetSession::poll`
(`sync_net_shared`), входящие — `LuaApi::pump_net` (в главном цикле приложения).
Хендлеры `on_rpc` принадлежат модулю: `gwe.net._drop_module(module)` снимает их при
выгрузке/hot-reload; неудачная загрузка модуля также откатывает его сетевые хендлеры;
при reload старые хендлеры снимаются до пересборки, при ошибке — восстанавливаются.
Ошибка Lua в `on_rpc`-колбэке изолируется `pcall` и не ломает остальные хендлеры и сеть.

Образец `samples/mods/mp_demo/main.lua` (копируется в
`<root>/gamedata/scripts/mp_demo/main.lua`): эхо `ping` → `pong`, `chat` → именованное
событие `net_chat` + лог, `hello`, подписка на пять сетевых событий, периодический
`gwe.net.rpc("ping", tick)` с клиента (раз в 120 тиков) и экран `mp_demo` со счётчиками
событий (обновляется через `set_text`). Без сети модуль инертен.

HUD: `gwe-app/src/hud_app.rs` получил `HudApp::set_net_indicator(Option<NetIndicator>)`
и бейдж `build_net_badge` в правом верхнем углу:
`NET {host|client} {connected|connecting} | peers N/M | ping X ms | drops K`
(без сессии/после `shutdown()` узлы не добавляются; нечисловой/отрицательный RTT
показывается как `0.0`). `NetIndicator` собирается в `NetSession::net_indicator()`
(`rtt_last_ms` обновляется по pong, `drops` из статистики транспорта).

Флаги (только автоматизация прогонов/демо):

- `--net-script <spec>` — клиентский сценарий интентов после подключения:
  `wait:<ms>`, `fire[:<id>|nearest]`, `reload`, `interact[:<id>|nearest][:none|dialog|trade|use]`,
  `use[:<id>|nearest]`, `pickup[:<id>|nearest]` (через запятую; `nearest` ждёт появления
  подходящего объекта в реплике). Требует `--connect`.
- `--net-demo-item` — хост добавляет синтетический `medkit` (`key 1999999`) рядом со
  спавном игрока (или в `[0,0,0]`); требует `--host`.
- Оффлайн без `--host/--connect` сетевые модули не создаются: `NetSession` не
  инстанцируется, HUD-бейдж не строится, Lua-мост `gwe.net` ничего не вызывает;
  `--net-auto-move` и прежние флаги работают как раньше.

### 11.5. Тесты и замеры волны 22C

- `cargo test -p gwe-net --lib` — **87** тестов (в т.ч. новый `hostile_oversized_and_...`:
  все префиксы валидных пакетов тегов 13/14/15, переполнение varint/u32, огромные
  счётчики/длины, неизвестные теги/версии/виды/контексты, 3 хвостовых байта, 2048
  мусорных пакетов — только `Err`, без паники; прежние 86 зелёные).
- `cargo test -p gwe-app --bin gwe` — **305 passed, 3 ignored** (+ 16 `console_app_tests`,
  + 4 `log_capture_tests`). Новые тесты 22C:
  - `net_app::intents::tests` (15): разбор скрипта, цели по реестру, события/пакеты;
    7 authority-тестов: неизвестный пир/`SERVER`/`NONE`/`Duplicate`/`seq` назад,
    токен-бакет 10 + пополнение 10/с и потолок burst, смерть/без оружия/кулдаун 250 мс/
    пустой магазин/перезарядка 2 с/полный магазин/нет состояния пира, неизвестная цель/
    не-NPC/нет мира/вне 120 м/нет LOS/урон 20×5 = смерть/выстрел по мёртвому,
    interact/use (dialog/trade => `NotOwner`, дальность 4/3 м, неверный вид),
    pickup (вне 4 м, не предмет, неизвестный, один победитель, инвентарь, despawn,
    выход пира), именованные Lua-события и поля; `Duplicate`-реплей не повторяет
    урон/предмет; NaN/∞/нулевые id => `Invalid` без мутации; гонка двух пиров по
    летальному выстрелу — смерть один раз, второй `Unavailable ("not alive")`;
    микробенч: **0.059 мкс/интент** (`handle_intent`, принятый Fire с игроками,
    кулдауном и токеном) и **0.020 мкс/событие** (encode+decode+validate пакета из 32
    событий, 0.66 мкс/пакет), test-профиль.
  - `net_app::tests` (6): сквозной поток host+client (Fire aim-only → `net_sound`;
    Pickup → `net_item_picked`, despawn на клиенте и инвентарь пира; повтор
    `pickup`/`fire` => `Duplicate` без изменений; чужой peer id не попадает в очередь);
    гонка двух клиентов по одному предмету (оба интента в очереди до одного
    `service_world`, один победитель, второй `Unavailable` с id победителя, оба клиента
    сходятся); RPC туда-обратно через Lua-мост (sender/args) и отброс битых имён/
    payload'ов на проводе (без Lua-доставки и без счёта `rpc_recv`); переполнение
    очереди 64 интентов (`RateLimited`, `net_intent_rejected`, authority не тронута);
    гонка двух клиентов по летальному выстрелу через сеть (один победитель, смерть
    один раз, реплики обоих клиентов мёртвые, hp 0); доставка при **25 % потерь + 8 мс
    задержки + 10 % дублей**: `Pickup`, `Interact` (AnimEvent) и 5 выстрелов до смерти
    NPC — оба клиента получают все 18 событий (`damage 5, death 1, pickup 1, sound 5,
    anim 1`) в порядке `ReliableOrdered`, 0 отказов/дублей, `kills 1`, `rejected 0`;
    в прогоне теста: хост sent 113/recv 63, retransmits 12, dropped 36;
    клиенты sent 47/41, retransmits 3/0, dropped 14/17 (сиды фиксированы).
- `cargo test -p gwe-lua-api --test net_lua` — **9** тестов на реальной LuaJIT VM:
  оффлайн-ошибки `rpc`/`rpc_to`, роли/`local_peer`/`peers` на сервере/клиенте/оффлайне,
  лимиты аргументов (8), строк (256), имени (64), очередь 64, `pcall`-изоляция
  `on_rpc` (упавший средний хендлер не ломает первый/третий), входящие/исходящие
  RPC и именованные события, снятие/перезагрузка хендлеров модуля (`unload`,
  `reload`, failed load), образец `mp_demo` (`ping`→`pong`, `chat`→`net_chat`,
  подписки) и инертность `mp_demo` оффлайн (`sim_tick` 120 не создаёт RPC/событий,
  `stats` = 0). `cargo test -p gwe-lua-api --lib` — 28 зелёных.
- `cargo test -p gwe-net-udp` — 39 юнит + 35 интеграционных зелёных (транспорт не
  менялся); `gwe-world` — 50 + 2; `gwe-headless` — 44 + 14 + 3 (зелёные, включая новые
  `apply_net_damage`/LOS-экспорты);
  полный совместный прогон пакетов — 0 падений.

### 11.6. Реальные прогоны (debug `gwe.exe`, `factory`, loopback)

Корень ассетов — оверлей в `scratch` (junction'ы на `D:\Games\GlobalWarRust` + копия
`samples/mods/mp_demo` в `gamedata/scripts/mp_demo`), чтобы не менять игровые файлы.
Хост: `--root <overlay> --level factory --headless --sim --sim-agents 64 --combat
--ui-lua mp_demo --ui-hud --host --port 27134 --max-clients 2 --net-demo-item --play`.

1. **Headless host + 2 клиента (Alice/Bob, `--net-script`)**, 13.5 с:
   - хост: `intents recv 23 accepted 10 rejected 13 [not-owner=2 unavailable=11] |
     fire 6 reload 1 interact 1 use 1 pickup 1 | damage 103.3 kills 1 | events tx 16 in 9
     packet(s) | items 1 (taken 1) | rpc tx 57 rx 57`; `net: status host ... peers 2/2 |
     rtt 2.68 ms | pps tx 156.9 rx 150.9 | drops 0 | bytes tx 490562 rx 29710 | objs 64 |
     players 2 simulated + host | player ticks 708 | state tx 245` (≈ 37.7 КБ/с tx и
     2.3 КБ/с rx, включая 64 объекта репликации и 30 Гц `PlayerStates`; 13 с ≈ 160 пакетов/с
     на хост);
   - клиенты (оба): `events rx 9 packet(s) 16 event(s) [damage 6 death 1 pickup 1 sound 6
     anim 2 unknown 0] | rejects 6/7 | rpc tx/rx 28/28 и 29/29 | script 13/13 и 10/10`;
     `mp_demo: ... pings=58` на хосте (эхо ping→pong работает, RPC 57/57);
   - в логах: `accepted 'interact' seq 1` (интеракция с предметом), `accepted 'use' seq 2`,
     `accepted 'pickup' seq 1` (Bob), `accepted 'fire'` ×6, `accepted 'reload' seq 12`,
     `rejected 'interact' ... dialog is only allowed for the host owner ... [not-owner]`
     (дважды — unauthorized dialog от обоих клиентов), `rejected 'fire' ... agent 49 is
     not alive [unavailable]` после смерти (повторные выстрелы не добивают труп и не
     дают второго `Death`).
2. **Оконный клиент со скриншотом** (1280×720, 720 кадров, `--fps-cap 60 --no-vsync`,
   `--screenshot scratch/run22c-hud.png`, один клиент + хост 64 агента): PNG сохранён
   (1 458 905 Б, 62 135 цветов), на клиенте `events rx 11 packet(s) 20 event(s) [damage 8
   death 1 pickup 1 sound 8 anim 2] | rejects 13 | script 24/24`, хост `intents recv 24
   accepted 11 rejected 13 [not-owner=1 unavailable=12] | fire 8 reload 0 interact 1
   use 1 pickup 1 | damage 156.8 kills 1 | events tx 20 in 11 packet(s) | items 1
   (taken 1) | rpc tx 6 rx 6`; в HUD-бейдже видно подключение/ping, на панели `mp_demo`
   — счётчики `damage=8 death=1 pickup=1 sound=8 anim=2`.
3. **Оффлайн/старые флаги**: `--test-scene --headless --frames 120` без сети — exit 0,
   ни одной строки `net:`; `--test-scene --headless --host --net-auto-move` + клиент
   `--connect --net-auto-move` — `client 'MoveClient' joined (peer 1)` и
   `connected (host 'player', peer 1, ... level 'test_scene')`, 0 ошибок.

### 11.7. Найдено и исправлено по тестам/прогонам волны 22C

- Сырая строка `NET_PRELUDE` с `r#"..."#` ломалась на `select("#", ...)` — переведена на
  `r##"..."##` (LuaJIT VM падал на компиляции прелюдии).
- `ClientEventStats` был `Copy` с `Option<String>` — убран `Copy` (компиляция).
- `ClientReplication`/`DeltaReplica`: `apply_event_*` и `remove_object` добавлены в
  `DeltaReplica`; восстановлены пропущенные скобки `clear`/`impl` при вставках.
- Пропущенная обёртка `impl NetSession { ... }` и неверные позиции методов
  (`service_world`, `reject_intent`, `sync_net_shared`) — блок собран целиком.
- Хендлеры `gwe.net.on_rpc` не снимались при hot-reload/failed load модуля: добавлены
  `detach_net_module`/`finish_net_reload`/`_drop_module` и откат в `reload_module_vfs`/
  `load_module_vfs`; иначе reload терял новые хендлеры или оставлял старые.
- `gwe.net._drop_module` в Lua не инициализировал `dropped` (nil-арифметика) —
  исправлено, тест `unload_and_reload_drop_only_that_modules_rpc_handlers`.
- В `mp_demo` не было экрана — `--ui-lua mp_demo` не загружался в приложении
  (`module 'mp_demo' does not define screen`); добавлен минимальный экран `mp_demo`
  со строкой статуса, обновляемой по `set_text`.
- Реальные прогоны выявили не дефект кода, а подбор сценария: при 2 агентах ближайший
  NPC на `factory` был в 162 м (все `fire:nearest` → `out-of-range`), при 64 агентах —
  24.7 м в прямой видимости; выстрелы в headless-хосте (сотни тиков/с) догоняются
  регенерацией боя, поэтому в финальных прогонах два клиента стреляют по одному NPC
  с интервалом 350 мс (или один клиент с 260 мс), и смерть фиксируется один раз.
- Шаг `pickup:nearest` в `--net-script` ждёт появления предмета в реплике; если предмет
  уже подобрал другой клиент, шаг остаётся в ожидании (скрипт не «падает»). В реальных
  прогонах подбор делает один клиент, остальные действия адресуются явными id.
- `net_session_rpc...` тест считал `rpc_recv == 0` после двух валидных RPC — проверка
  исправлена на «не изменился после битых пакетов».

### 11.8. Ограничения волны 22C

- Нет модели здоровья/смерти самих игроков-пиров (`alive`/`armed`/боезапас — серверные
  флаги-хуки, урон получают только NPC `WorldSim`); PvP-урон и респавн — 23C.
- RPC не маршрутизируется между клиентами (только клиент ↔ хост), payload — только
  строки/числа/булевы значения, без таблиц.
- Переподключение/ресинк состояния после разрыва и восстановление инвентарей при
  реконнекте — 23C; сейчас выход пира чистит его инвентарь, предмет остаётся взятым.
- Клиент не рендерит подобранные/выпавшие предметы отдельным слоем (визуалы предметов
  остаются на хосте и скрываются хостом; клиент удаляет объект из реплики).
- `fire:nearest` в скрипте выбирает ближайшего живого NPC по реплике клиента; при
  быстрой симуляции headless-хоста (сотни тиков/с) регенерация боя (`8 HP/с`) успевает
  восстанавливать урон между редкими выстрелами — в реальном прогоне для гарантии
  смерти два клиента стреляют с интервалом 350 мс или один клиент чаще (260 мс).
- Host-игрок без `--play` не имеет `player_state`, поэтому `--net-demo-item` ставит
  предмет в `[0,0,0]` (с `--play` — рядом со спавном).
- LOS-проверка (`Blocked`) покрыта юнит-логикой, но в реальных прогонах фабрики
  заблокированных выстрелов не случилось (цель в прямой видимости); отдельного
  детерминированного теста на `Blocked` с геометрией уровня нет.
- Замеры сняты в debug-профиле (test-профиль для микробенча); release-прогон и
  профилирование под 8–16 клиентами — 23B.

## 12. Выделенный сервер `gwe-headless --dedicated` (волна 23A)

Волна 23A добавляет в `gwe-headless` режим выделенного сервера без рендера/GPU: тот же
авторитетный хост (`NetSession`), что и `gwe --host`, поверх `WorldSim` на фиксированных
60 Гц, с приёмом обычных клиентов `gwe.exe --connect` (протокол **v4**, без изменений;
клиенты 22A–22C и оффлайн-режим не затронуты).

### 12.1. Общая библиотека: `gwe-sim` и `gwe-net-session`

- **`crates/gwe-sim`** (`gwe_sim`) — ядро симуляции, вынесенное из библиотеки
  `gwe-headless`: `sim.rs` (`WorldSim`, `SimConfig`), `combat.rs`, `sim_snapshot.rs`,
  `alife_bridge.rs`, `lua_bridge.rs`. Библиотека `gwe-headless` реэкспортирует их
  (`pub use gwe_sim::{sim, alife_bridge, lua_bridge}`), поэтому существующие пути
  `gwe_headless::sim::*` и интеграционные тесты не менялись.
- **`crates/gwe-net-session`** (`gwe_net_session`) — общая сессия хоста/клиента,
  извлечённая из `gwe-app` без изменения протокола: `net_app.rs` (`NetSession`,
  `NetConfig`, `LevelIdentity`, `ItemsSource`), `net_app/{replication,players,intents}.rs`,
  а также `player.rs`, `player_step.rs`, `player_clock.rs`, `water_field.rs` (серверная
  симуляция пиров `ServerPlayers` использует тот же `PlayerSystem`, что и локальный игрок;
  из `gwe-render` нужны только типы данных `ViewFocus`/`WORLD_VERTEX_FLOATS` — GPU не
  создаётся). `gwe-app` подключает крейт и реэкспортирует модули
  (`use gwe_net_session::{net_app, player, water_field};`), так что поведение приложения и
  его тесты не изменились: тесты `net_app` (102 passed, 2 ignored) теперь живут в
  `gwe-net-session`, тесты `gwe-app` — 203 + 16 + 4 (те же 305 passed / 3 ignored).
- `ItemsSource` — маленький трейт-мост для `NetSession::configure_items`: в `gwe-app` его
  реализует `ItemsApp`, у выделенного сервера — свой список предметов без статических
  визуалов. `RemoteActorView` переехал в `net_app::players` и реэкспортируется из
  `gwe-app::sim_view`.
- Добавлены только аддитивные аксессоры `NetSession`: `host_session_counts()`
  (`joins, leaves, rejects`), `transport_stats()`, поля-счётчики сессии; протокол и
  сообщения не трогались.

### 12.2. Флаги CLI `gwe-headless`

| Флаг | Значение |
|---|---|
| `--dedicated` | Включить выделенный сервер (без рендера/окна; `--headless` принимается как no-op) |
| `--level <lvl>` | Уровень (перекрывает `[server] level`; иначе `factory`) |
| `--root <dir>` | Корень ассетов (`<root>/gamedata`, `<root>/appdata`) |
| `--port N` | UDP-порт (`0..65535`, `0` = эфемерный; перекрывает `[server] port`, умолч. 27015) |
| `--max-clients N` | Слоты клиентов `1..64` (перекрывает `[server] max_clients`, умолч. 8) |
| `--name <text>` | Имя сервера (перекрывает `[server] name`, умолч. `gwe-dedicated`) |
| `--config <ltx>` | Конфиг; относительный путь считается от `--root`, умолч. `<root>/appdata/mp_server.ltx` |
| `--frames N` | Прогнать `N` тиков сервера на 60 Гц и выйти штатно; `0` (умолч.) — до Ctrl+C/SIGINT |
| `--save <slot>` | Записать сейв сервера (слот `GWESAVE` v1, см. 12.5) при завершении; алиас `--save-slot` |
| `--load <slot|path>` | Загрузить сейв сервера (слот или legacy-путь `GWESNAP`) перед стартом прослушивания; алиас `--load-slot` |
| `--net-demo-item` | Добавить синтетический `medkit` рядом со спавном первого подключившегося клиента |
| `--sim-agents N` | Алиас `--agents` (число агентов мира; умолч. 1000) |

Симы-флаги `--agents`, `--hz`, `--plan-budget*`, `--nav-*`, `--no-nav`, `--combat*`,
`--heal-threshold`, `--alife*`, `--lua*`, `--warmup`, `--threads`, `--cvar`, `--exec`
работают как в обычном world-sim режиме и передаются в `WorldSim` (`SimConfig`);
`--hz` у сервера по умолчанию 60, а сетевой слой игроков всегда 60/30 Гц. Флаги
`--port/--max-clients/--name/--config/--frames/--save/--load/--net-demo-item` без
`--dedicated` отклоняются (`... requires --dedicated`).

### 12.3. Конфиг `<root>/appdata/mp_server.ltx`

Секция `[server]` (необязательная: отсутствие файла = встроенные умолчания, отсутствие
явного `--config` — ошибка). Ключи (регистр не важен, `;`/`//`-комментарии, кавычки
снимаются):

| Ключ | Допустимо | Умолч. |
|---|---|---|
| `port` | `0..65535` (0 = эфемерный) | 27015 |
| `max_clients` | `1..64` | 8 |
| `name` | 1..32 печатных символа (как `--name`) | `gwe-dedicated` |
| `level` | имя уровня без `/`, `\`, `..`, control | `factory` |
| `tick_rate` | только `60` (протокол игроков фиксирован 60 Гц) | 60 |
| `interest_radius` | `(0, 10000]` м | 250 |
| `interest_hysteresis` | `[0, 1000]` м | 25 |
| `snapshot_hz` | `1..60` Гц | 20 |

Неизвестные ключи — предупреждение в лог (`unknown [server] key '...' ignored`), не
ошибка. Приоритет: **CLI > LTX > умолчания**; все значения валидируются на старте
(`load_settings`), ошибка печатает понятную причину и код выхода 2. `interest_radius`/
`interest_hysteresis`/`snapshot_hz` уходят в `ReplicationConfig` (`with_interest`,
`with_snapshot_hz`); на 23A это те же 20 Гц/радиус 250 м, что у хоста приложения, — их
тюнинг под бюджет и приоритизация относятся к 23B (реализовано в §13.4).

### 12.4. Цикл сервера и логи

`DedicatedServer::start` (в `crates/gwe-headless/src/dedicated.rs`): загрузка настроек →
`WorldSim::new` (+ опциональный `--load`) → `level_identity` (те же хеши `level.geom`/
`level.cform`/`level.ltx`/`system.ltx`, что у `gwe --host`) → `NetSession::start_with_replication`
(bind UDP, `net: listening ...`) → `configure_players` (авторитетные `ServerPlayers`,
спавн пиров через `find_spawn_center` по фокусу из AABB `level.cform`, как в приложении)
→ предметы уровня из `level.spawn` (`ItemsSource`, без визуалов; `level.spawn` фабрики
сейчас даёт 0 предметов) + опциональный demo-item → при `--lua <mod>` установка Lua-моста
`gwe.net` (`sim.lua().api.net()` в сессию, `pump_net()` каждый тик).

Один тик (`tick_once`, 60 Гц с пейсингом по wall-clock, при отставании пропущенные тики
отбрасываются, без догоняющего «взрыва»):

1. `session.poll()` — приём датаграмм, handshake, ping/pong, ввод клиентов и
   `host_player_pump` (фиксированные 60 Гц симуляции пиров, `PlayerStates` 30 Гц);
2. ленивое размещение `--net-demo-item` у спавна первого пира;
3. `session.service_world(Some(&mut sim))` — валидация и применение интентов (22C);
4. `pump_net()` Lua-моста (входящие RPC/события в `gwe.events`/`gwe.net`);
5. `sim.tick()` — `WorldSim` (+ALife/Lua/бой по флагам);
6. `session.replicate_world_sim(&sim)` — снапшоты 22A (20 Гц, interest-set) + предметы.

Логи: `dedicated: config ... loaded` / `no config ...`, строка настроек, `dedicated: world
ready ...`, `net: listening on 0.0.0.0:PORT (...)` (из `NetSession`), `dedicated: player
layer enabled ...`, `dedicated: items N ...`, `dedicated: Lua gwe.net bridge installed`,
`net: client 'Name' joined (peer N)`, `net: rejected client 'Name' (peer N): <причина>
[<код>]` (несовпадение уровня/протокола/хешей, `server full`), `net: client 'Name' left
(peer N, <причина>)`, `net: client handshake timeout`, периодический `net: status host ...`
раз в секунду и `activity_status` (интенты/события/items/rpc) при активности. Штатное
завершение (Ctrl+C, `--frames`, `SIGINT/SIGTERM`): `session.shutdown()` рассылает
`Disconnect` подключённым клиентам, печатает финальный `net: status`, `net: listening
stopped`, `dedicated: snapshot saved ...` (если `--save`) и одну строку `dedicated: summary
...` (тики, joins/leaves/rejects, интенты по видам, события, репликация, тики игроков,
Lua RPC/события, тайминги тика/полла, UDP-пакеты/байты/КБ/с, retransmits/drops).
`--frames` считает тики сервера (не тики `WorldSim`: тёплые тики `--warmup` идут до).

### 12.5. Сейв сервера (`--load <slot>` / `--save <slot>`, волна 44E): что входит и чего нет

С 44E dedicated-сервер пишет и читает полноценный слот **`GWESAVE\0` v1**
(`<root>/appdata/saves/<slot>.gwesave`, `gwe_save::SlotManager`, атомарная запись; алиасы
флагов `--save-slot`/`--load-slot`; путь вместо имени слота → ошибка `invalid save slot
name`). Формат, политика секций и проверки — `docs/saves.md` §9. Секции: `Meta` (уровень +
`fingerprint`, протокол v4, тик/hz/агенты, сводка `[server]`-настроек, ALife/Lua/combat),
`World` (`WorldSim`-снапшот `GWESNAP\0` v2), `Players` (все пиры `ServerPlayers`: позиция/
скорость/взгляд/grounded/flags/`acked_seq`, `last_accepted_seq`/`last_applied_seq`,
`commands_applied`, очередь `InputCommand` ≤ 64, опциональный хост-игрок, тик симуляции
игроков, удерживаемые reconnect-сессии `token/name/peer/remaining_ms`), `Items` (предметы:
ключ/spawn id/секция/кол-во/позиция/визуалы/`taken_by` + инвентари пиров), `Intents`
(по пиру: alive/armed, ammo, `reload_until_ms`, `last_fire_ms`, `last_seq`, `tokens`,
`last_token_ms` + база часов сессии `now_ms`). Протокол v4 не менялся; `PROTOCOL_VERSION`
остаётся 4.

- `--save <slot>` — при штатном завершении (`--frames`, Ctrl+C/SIGINT) после остановки
  сессии (без тика между остановкой и записью). Лог: `dedicated: save written slot='...'
  path='...' bytes=N sections=5 [Intents, Items, Meta, Players, World] tick=T players=P
  items=I unknown=0 [] | encode=X ms write=Y ms`; блок `save ...` дописан в финальную
  строку `dedicated: summary`.
- `--load <slot>` — до старта прослушивания; проверяются контейнер (magic/CRC/усечение),
  метаданные (уровень/отпечаток), политика секций (неизвестная опциональная сохраняется и
  пишется обратно при следующем `--save`, неизвестная обязательная → отказ), `Meta`
  (уровень, отпечаток, протокол, число агентов, hz/`tick_rate`, ALife, Lua-модуль, combat),
  все секции (лимиты/NaN/дубликаты/ключи предметов) и только потом мир и сессия
  (`WorldSim::load_snapshot`, `NetSession::apply_server_sections`); любая ошибка → сообщение
  и код выхода 2, мир/сессия не меняются. Логи: `dedicated: save loaded ... | read=X ms
  decode=Y ms world=Z ms`, `dedicated: save session restored players=P held=H dropped=D
  items=I authority_peers=A | apply=W ms`.
- **Legacy `GWESNAP\0`** (снапшот 23A) по-прежнему читается, если передать **путь** к файлу:
  world-only (`dedicated: legacy GWESNAP snapshot loaded ... | world only: players/items/
  intents are not restored`); слот, в котором лежит `GWESNAP\0`, отвергается с подсказкой.
- **Reconnect после загрузки**: сохранённые игроки удерживаются в reconnect-таблице (23C,
  §14.2, §14.10). При `--save` grace-записи сохраняются с остатком окна, присоединённые
  клиенты с токеном — с полным окном `[server] reconnect_grace_s`; после `--load` остаток
  урезается до текущего окна (`0` = grace выключен → игроки отбрасываются). Клиент с
  сохранённым токеном в пределах окна резюмирует сессию (позиция/патроны/инвентарь + полный
  базовый ресинк); свежий клиент спавнится заново, удерживаемое состояние паркуется (23C).
  Игроки без токена (старые v4-клиенты) отбрасываются: их предметы остаются `taken`
  (дубликатов подбора нет), инвентарь удаляется. `--net-demo-item` при `--load`
  игнорируется (демо-предмет уже в `Items`). Счётчики summary после загрузки начинаются
  заново.

**Не входит в сейв сервера (ограничения):** Lua VM и Lua-хуки `gwe.save.*` (модуль
открывается заново), состояние репликации (object id/базовые тики — после загрузки каждый
клиент получает полный базовый снапшот), счётчики интентов/RPC, периодическое сохранение
(только на штатном завершении).

**Тесты и замеры 44E** (2026-12-28, `cargo test --offline -p gwe-headless -p gwe-net-session
-p gwe-save`): `gwe-net-session` — 130 passed + 2 ignored (10 новых
`net_app::server_save::tests`: roundtrip секций, усечения/бит-флипы/мусор, лимиты, NaN,
чужая версия payload); `gwe-headless` — 16 lib (7 новых `dedicated::tests::save`: имена
слотов, `Meta`, политика секций, реальный `factory` save→load с игроком/предметом/
патронами/инвентарём и resume по токену, загрузка с `grace = 0`, детерминизм
`save → load → 4 тика` против эталона 14 тиков, legacy/неизвестные секции/битый CRC/
усечение/несовпадение уровня и числа агентов) + 3 ignored + 16 bin + 3 `alife_reactions`;
`gwe-save` — 20. Реальные прогоны (debug `gwe-headless.exe`, release `gwe.exe` 8c7fa6e,
`factory`, loopback): сервер `--agents 64 --no-nav --combat --net-demo-item --frames 720
--save 44e-smoke` + клиент Alice (`--net-auto-move`, 420 кадров) → `net: client 'Alice'
joined (peer 1)`, `dedicated: save written ... bytes=28667 ... players=1 items=1 ... |
encode=0.05 ms write=1.10 ms`; второй запуск `--load 44e-smoke --save 44e-smoke2 --frames
720` + клиент Bob (release v4 без resume-токена) → `dedicated: save loaded ... bytes=28667
... players=1 items=1 ... | read=0.08 ms decode=0.09 ms world=1.22 ms`, `dedicated: save
session restored players=1 held=0 dropped=1 items=1 authority_peers=1 | apply=2.57 ms`
(игрок без токена отброшен, предмет остался `taken`), `net: client 'Bob' joined (peer 1)`,
тик мира продолжил с 721 до 1441, `save written ... bytes=28442 ... players=0 items=1 ...
encode=0.05 ms write=1.78 ms`. 1000 агентов (`--agents 1000 --no-nav --frames 120`): слот
**423 423 Б**, `encode=0.71 ms write=2.45 ms`; `--load` — `read=0.18 ms decode=0.59 ms
world=2.20 ms session=0.02 ms`.

### 12.6. Тесты и замеры

- `cargo test -p gwe-headless` — **16 lib** (23A: настройки/валидация LTX и CLI,
  `spawn_feet`/`level_focus` без ассетов, идемпотентное завершение, интеграция на реальном
  `factory` (2 клиента, max_clients, отказы `level mismatch`/`geom hash mismatch`,
  битые/oversized датаграммы, движение/предикт, pickup/damage/sound события, репликация,
  выход клиентов), round-trip слота `--save`/`--load`; 44E: 7 тестов
  `dedicated::tests::save`, см. 12.5) + **3 ignored** (тяжёлые замеры 4/8/16 клиентов,
  см. §13.7) + **16 bin** (в т.ч. `parses_dedicated_flags_and_defaults`: все флаги, алиас
  `--sim-agents`, запрет dedicated-флагов без `--dedicated`, отказ плохих значений) +
  **3** интеграционных `alife_reactions`.
- `cargo test -p gwe-net-session` — **109 passed, 2 ignored** (102 в 23A + 7 тестов 23B,
  см. §13.6; все тесты 21C/22A/22B/22C из `gwe-app/src/net_app*` + `player*`/`water_field`;
  перенесены без изменений логики, 2 реальных водных теста ушли в `gwe-app`).
- `cargo test -p gwe-sim` — **44** (бывшие lib-тесты `gwe-headless`: sim/combat/snapshot/
  lua_bridge); `gwe-app` — **203 + 16 + 4** (1 ignored); `gwe-net` 87; `gwe-net-udp` 39 +
  интеграционные; `gwe-world` 50 + 2 + 1; `gwe-lua-api` — все зелёные (см. отчёт волны).
- **Встроенный замер** (`dedicated_1000_agents_four_clients_cpu_and_traffic`, ignored,
  debug-профиль, `factory`, 1000 агентов, 4 loopback-клиента, 600 тиков ≈ 12 с):
  тик сервера avg **4.41 мс**, p95 **6.94 мс**, max **14.0 мс**; `poll` avg **789 мкс**,
  p95 **1199 мкс**; `ServerPlayers` avg **577 мкс/тик**; UDP tx **590 КБ/с** всего
  (**≈148 КБ/с на клиента**), rx 14 КБ/с; retransmits 3, drops 0; 800 снапшотов
  (`full 4`, spawns 3792). Это выше ориентира 32–64 КБ/с на клиента: при 1000 агентах в
  радиусе 250 м в interest-set попадает почти весь мир; в 23B закрыто — см. §13.7
  (50–61 КБ/с на клиента при 4/8/16 клиентах). Замер 23A снят в debug, не release.
- **Реальный прогон** (debug `gwe-headless.exe` + 2 × `gwe.exe`, loopback, overlay-корень
  с `appdata/mp_server.ltx`, `mp_demo` в `scripts/`): сервер `--dedicated --root <overlay>
  --level factory --config appdata/mp_server.ltx --port 27160 --max-clients 4 --sim-agents
  64 --combat --lua mp_demo --alife --alife-squads 50 --net-demo-item --frames 1080`;
  клиенты `gwe.exe --root <overlay> --level factory --headless --play --sim --sim-agents 64
  --ui-lua mp_demo --ui-hud --net-auto-move --connect 127.0.0.1:27160 --name Alice|Bob
  --frames 420 --net-script ...`. Итог: `joins=2 leaves=2 rejects=0`, `intents recv=5
  accepted=2 rejected=3 [blocked=3] [fire=1 pickup=1] dmg=20.0`, `events tx=3 in 2
  packet(s)`, `replication snapshots=237 full=2 spawns=104 despawns=2`, `lua rpc=6 events=3`
  (`mp_demo` ping/pong на сервере), `players ticks=1086 avg=181 мкс/тик`, тик avg **1.64 мс**
  (p95 3.37, max 84 мс — первый тик/хитч), `poll` avg **334 мкс** (p95 1.21 мс), UDP tx
  **370 057 Б ≈ 17.3 КБ/с**, rx 61 431 Б ≈ 2.9 КБ/с, retransmits 0, drops 1; клиенты
  видели друг друга (`players 1 remote`), 65 объектов (64 NPC + предмет), получили
  события (`events rx ... [damage 1 pickup 1 sound 1]`), оба скрипта отработали
  (`script 3/3`, `2/2`), при выходе — `client ... left ... quit` и `net: listening stopped`.
  В первом прогоне (скрипт `wait:1800,pickup:nearest,...` — игрок к этому моменту уже
  отошёл от предмета) `intents recv=5 accepted=2 rejected=3 [blocked=2 out-of-range=1]`,
  `fire 2`, `damage 40`, `rpc tx 8 rx 8`, tx ≈ 15.9 КБ/с, тик avg 1.64 мс (p95 3.11),
  340 снапшотов. Оконный скриншот клиента в 23A не снимался (прогоны headless).

### 12.7. Ограничения волны 23A

- Нет локального игрока-хоста (`--play` у сервера отсутствует): `PeerId::SERVER`-игрок не
  симулируется, только клиентские пиры (как в 22B для клиентов хоста); `dialog`/`trade`
  интенты клиентов по-прежнему `NotOwner`.
- На `factory` точка спавна пиров (`find_spawn_center` по центру AABB `level.cform`)
  находится в закрытом месте: NPC в радиусе 120 м есть, но LOS с этой точки — нет;
  бой/урон проверены интеграционным тестом (сервер размещает пира рядом с целью через
  `ServerPlayers::set_peer_state`), а в реальном прогоне выстрелы `fire:nearest` частью
  `Blocked` — выбор спавн-точки уровня (`level.spawn` player_start и т.п.) не входит в 23A.
- Сервер грузит `level.spawn` предметы без визуалов; подбор работает через demo-item или
  реальные предметы уровня (на `factory` их 0).
- 44E закрывает сохранение игроков/предметов/интентов (`GWESAVE`, см. 12.5); периодического
  сохранения по-прежнему нет (только на штатном завершении), Lua-хуки `gwe.save.*` сервер не
  вызывает.
- Трафик 1000 агентов × 4 клиента ≈ 148 КБ/с на клиента (debug) — вне бюджета 23A; в 23B
  закрыто: 50–61 КБ/с на клиента при 4/8/16 клиентах (бюджет 52 КиБ/с, см. §13).
- В 23A замеры сняты в debug-профиле; release-замеры 23B — в §13.7, LAN-beacon — 23C.

## 13. Масштаб, приоритизация и трафик (волна 23B)

Волна 23B добавляет в общий слой репликации (`gwe-net-session::net_app::replication`)
политику трафика: приоритеты сущностей, ступенчатую частоту по расстоянию, пер-клиентский
бюджет со смещением записей, подрезку по эпсилону, коалесцинг одинаковых неотквантованных
дельт, ограниченные очереди и статистику по каждому клиенту. **Протокол v4 и формат
сообщений не менялись**: используются существующие маски полей и квантование кодека 22A,
полный снапшот при входе/ресинке и накопительные дельты относительно подтверждённой базы
сохранены. `gwe-app --host` и `gwe-headless --dedicated` получают одни и те же значения по
умолчанию через `ReplicationConfig::default()`.

### 13.1. Политика: приоритеты, частоты, эпсилон

Каждая запись кандидата на публикацию (спавн, деспавн, дельта объекта) получает класс
`SendPriority` и (для дельт объектов) делитель частоты. Публикации идут с частотой
`snapshot_hz` (по умолчанию 20 Гц); счётчик публикаций `publish_seq` монотонен и не зависит
от номера тика симуляции.

| Сущность / изменение | Приоритет | Частота | Условие |
|---|---|---|---|
| Деспавн (ушёл из interest-set / удалён) | High (critical) | каждая публикация | lifecycle-запись, не режется частотой; при нехватке бюджета остаётся в очереди |
| Спавн: игрок или ближняя сущность | High | каждая публикация | `kind` не `0`/NPC/предмет, либо расстояние ≤ `interest_radius * near_fraction` |
| Спавн: далёкая движущаяся/недавно изменённая | Normal | каждая публикация | иначе; при нехватке бюджета откладывается (см. 13.2) |
| Спавн: далёкая покоящаяся | Low | каждая публикация | откладывается первой |
| Смена `HP`, признака жизни, команды или других флагов | High (critical) | каждая публикация | особый случай флага движения NPC описан ниже |
| У NPC из всех флагов меняется только `FLAG_MOVING`, HP прежнее | High | каждая публикация | уступает критическим и давно ожидающим изменениям |
| Игрокоподобный `kind` (не `0`, не NPC, не предмет) | High | каждая публикация | задел на replicated-игроков (сами игроки идут `PlayerStates` 30 Гц отдельно) |
| Ближняя сущность (`dist ≤ near_radius`) | High | каждая публикация | `near_radius = interest.radius * near_fraction`, по умолчанию 125 м при радиусе 250 м |
| Недавно изменённая сущность | High (в сортировке бюджета) | по дистанционной ступени | менялась на проводе в последние `recent_snapshots` публикаций (20 ≈ 1 с при 20 Гц) |
| Далёкая движущаяся (`speed > 0.05` м/с или `FLAG_MOVING`) | Normal | 1/`far_rate_divisor` (по умолчанию каждый 2-й снапшот) | фаза публикации описана ниже |
| Далёкая покоящаяся | Low | 1/`idle_rate_divisor` (по умолчанию каждый 4-й) | при наличии изменений, кроме HP и флагов |
| Неизменившаяся по проводу сущность | — | не шлётся | `diff_mask` пуст (квантование 1/128 м, углы u16/оборот и т.д.) |
| Далёкое чисто позиционное смещение < `far_position_epsilon_m` | — | пропуск | по умолчанию 0.02 м; изменение накапливается против базы и уйдёт при превышении |

«Недавно изменённая» определяется по глобальной карте `last_change: object_id → publish_seq`
(обновляется при изменении состояния на точности провода). Она поднимает приоритет в
сортировке бюджета, но не отменяет дистанционную ступень частоты (далёкая движущаяся
сущность всё равно идёт 1/2). Изменения HP и флагов, включая `FLAG_MOVING`, а также
обновления игроков доступны в каждой публикации.

Обычно при делителе `d > 1` запись допускается, когда `publish_seq % d == 0`.
Если при 64 и более видимых объектах дельта клиента впервые не помещается в бюджет,
со следующей публикации сервер распределяет далёких NPC этого клиента по фазам
`publish_seq % d == object_id % d`. Режим сохраняется до переподключения, даже если
толпа разошлась. Чтобы не отправить обычную позу дважды подряд при смене фазы или
сразу после срочной отправки, сервер ждёт не менее `d` публикаций с последней отправки
объекта. При неизменной ступени и достаточном бюджете ближайшее такое окно наступает
через `d…2d−1` публикаций, затем повторяется каждые `d` публикаций. Смена HP или
флагов по-прежнему допускается сразу.

Спавны/деспавны не режутся ступенями частоты (lifecycle), но могут быть отложены
бюджетом: клиент не получает объект в этом снапшоте и получает его в следующей
публикации, когда бюджет позволит (см. 13.2).

### 13.2. Бюджет, очереди, коалесцинг и состояние клиента

- **Бюджет на клиента**: `send_budget_kbps` КиБ/с (по умолчанию **52**; `0` —
  безлимит). На публикацию доступно `floor(send_budget_kbps * 1024 / snapshot_hz)` байт;
  конверт, тик, заголовок дельты и счётчики вычитаются консервативно
  (`delta_fixed_overhead`). Полный снапшот при входе или повторной синхронизации
  передаётся вне бюджета дельт.
- **Порядок отбора** при нехватке байтов учитывает возраст изменения. Сначала идут
  критические записи, затем давно ожидающие, переключения движения NPC и остальные
  по обычным классам. Внутри группы важны срок повышения приоритета или давность
  отправки, затем расстояние и идентификатор. После пропущенного периода частоты
  обычная запись получает High. Если всё помещается, сортировка по приоритету не нужна.
- **Повышение приоритета** выше переключений движения привязано к окну 300 мс
  (`P = ceil(0.3 × snapshot_hz)` публикаций). От более позднего из двух событий,
  начала расхождения и последней отправки, отсчитывается `max(1, P − d + 1)`
  публикаций, где `d` — фактический делитель записи. При 20 Гц и `d = 1/2/4` пороги
  равны 6/5/3 публикациям. После переполнения при 64 и более видимых объектах
  для ближнего изменения также даётся одна публикация запаса. Порог ближних
  становится `max(1, P − 1)`, то есть 5 при 20 Гц. Критические записи по-прежнему
  идут первыми. Так редкая запись получает повышенный приоритет уже
  в последнем подходящем окне перед превышением порога. Повтор без ACK остаётся
  в ротации. Частота и бюджет сохраняются, верхняя граница задержки не гарантирована.
- **Диагностика перегрузки** в [плане 111](../plans/111-remaining-work-roadmap.md#repeat3c) отделяет отказы при заполнении очереди неподтверждённых подключений от последующих сбросов. Стенд считает тики между обнаружением изменения и наблюдаемым применением на клиенте в трёх группах по расстоянию и движению.
- **Что значит «отложена»**: запись не теряется. Сервер хранит для каждого клиента
  **известное состояние клиента** (`HostClient::states: object_id → ObjectState`),
  обновляемое только по `SnapshotAck`: для тика `T` из кольца снапшотов берётся состояние
  и применяются только те записи, что реально были в отправленном на тике `T` снапшоте
  (списки `spawned`, `updated`, `despawned` в `SentSnapshot`). Отложенные записи не
  входят в список и на следующей публикации снова сравниваются со старым состоянием
  клиента (`diff_mask`), пока не попадут в бюджет. Поэтому потеря пакета/ack, как и в 22A,
  покрывается кумулятивной дельтой, а частичный из-за бюджета снапшот не «затирает»
  отложенные изменения. Счётчик `dropped_records` — это число **отсрочек** (записей, не
  влезших в бюджет на данной публикации), а не потерь в сети.
- **Коалесцинг устаревших дельт**: отпечаток содержимого дельты (FNV-1a по `base_tick`,
  признаку full, id/kind/состоянию спавнов, id+payload объектов, despawn id; тик не входит)
  запоминается при отправке. Если клиент ещё не подтвердил отправленное, а новая дельта
  совпадает по отпечатку, она не отправляется повторно в течение
  `coalesce_resend_snapshots` публикаций (по умолчанию 4 ≈ 200 мс при 20 Гц), после чего
  повторяется (страховка от потери пакета/ack). Это убирает дублирование одинаковых
  полных/кумулятивных дельт при задержке ack.
- **История отправок** каждого клиента ограничена
  `SENT_HISTORY = 32` записями без подтверждения. В общем кольце по умолчанию
  `history = 64` снапшота. Подтверждённое состояние хранится отдельно. Сервер
  повторно отправляет полный снапшот при заполнении истории отправок или когда
  вытеснена самая старая ещё не подтверждённая отправка.
  На транспорте очередь ограничена `max_pending_bytes` (256 КиБ) и
  `max_ordered_bytes`, переполнение возвращает ошибку отправки (неуспешная unreliable-дельта
  просто будет переслана следующей кумулятивной, надёжные — ретранслируются).
- **Память на кодирование** ограничена числом видимых объектов (`MAX_SPAWNS = 4096`).
  Каждая допущенная по частоте дельта объекта кодируется один раз во временный
  `DeltaWriter`. Размер берётся по диапазону байтов. В сообщение копируются только
  прошедшие отбор диапазоны. Буфер очищается между клиентами и освобождается после
  публикации. Отложенные записи не накапливают закодированные данные.
- **Отказ `Oversized`** откатывает отметку `last_sent` только если она относится
  к отклонённой публикации. При запоздалом отказе сервер также исправляет ссылки
  на неё в более новых записях отката в пределах `SENT_HISTORY`. Это сохраняет
  более свежую отправку и исключает возврат к уже отклонённой при втором отказе.
- **Пер-клиентская статистика**: `ClientTrafficStats` —
  `snapshots_sent/full_snapshots_sent/bytes_sent/spawns_sent/despawns_sent/objects_sent`,
  `dropped_records/rate_skipped/epsilon_skipped/coalesced/history_evictions`,
  `high_records/normal_records/low_records`, а также счётчики видимых сущностей по
  приоритетам и ступеням частоты (`visible_entities`, `high/normal/low_entities`,
  `full_rate_entities/far_rate_entities/idle_rate_entities`). Агрегат —
  `HostReplicationStats` (`bytes_sent`, `dropped_records`, `rate_skipped`,
  `epsilon_skipped`, `coalesced`, `history_evictions`, `high/normal/low_records`).
- **Оценка байт**: `bytes_sent` — оценка длины закодированной дельты (конверт + тик +
  заголовок + записи), точная для выбранных записей; транспортные заголовки UDP/кадра и
  `PlayerStates` в неё не входят (см. 13.7).

### 13.3. Interest-set: позиции игроков, сектора, гистерезис

- `NetSession::sync_client_viewers_from_players()` (новый публичный метод, вызывается перед
  каждой публикацией `replicate_world_sim` и в `host_broadcast_players`) выставляет
  каждому подключённому клиенту центр interest-set по **реальной авторитетной позиции
  игрока** из `ServerPlayers::state_of(peer)` — а не по умолчанию `[0, 0, 0]`. Клиенты без
  авторитетного состояния сохраняют прежний viewer; явный `set_client_viewer` по-прежнему
  доступен (тесты/скрипты).
- Радиус/гистерезис входа-выхода (`InterestSet`: вход при `dist ≤ radius`, выход при
  `dist > radius + hysteresis`) и опциональный фильтр секторов
  (`set_client_visible_sectors` + `ReplicationConfig::with_sectors(true)`, объекты без
  сектора при активном фильтре сохраняются консервативно) — без изменений с 22A;
  добавлены тесты на viewer из позиции игрока и на синтетические сектора/гистерезис.
  В выделенном сервере данные `SectorGraph` пока не заполняются (у `objects_from_sim`
  `sector = None`), поэтому фильтр секторов там фактически выключен; API и тесты
  синтетические — подключение секторов остаётся отдельной задачей.

### 13.4. Конфиг `[server]` и CLI

Новые ключи `<root>/appdata/mp_server.ltx`, секция `[server]` (неизвестные ключи —
предупреждение; значения валидируются на старте, код выхода 2):

| Ключ | Допустимо | Умолч. | Смысл |
|---|---|---|---|
| `snapshot_hz` | `1..=60` Гц | 20 | частота публикаций снапшотов (было в 23A) |
| `send_budget_kbps` | `0..=100000` КиБ/с (`0` = безлимит) | 52 | пер-клиентский бюджет снапшотов |
| `near_fraction` | `0.0..=1.0` | 0.5 | доля `interest_radius`, считающаяся «близкой» зоной |
| `far_rate_divisor` | `1..=8` | 2 | делитель частоты далёких движущихся/изменённых |
| `idle_rate_divisor` | `1..=8` | 4 | делитель частоты далёких покоящихся |
| `interest_radius` | `(0, 10000]` м | 250 | радиус входа interest-set (было в 23A) |
| `interest_hysteresis` | `[0, 1000]` м | 25 | полоса гистерезиса (было в 23A) |

CLI `gwe-headless --dedicated`: добавлен `--send-budget-kbps <K>` (перекрывает
`[server] send_budget_kbps`, `0` = безлимит; без `--dedicated` отклоняется
`--send-budget-kbps requires --dedicated`). Остальные ключи политики задаются в LTX.
Строка настроек сервера и `dedicated: summary` дополнены бюджетом/ступенями,
`dropped/coalesced/rate_skipped/eps_skipped` и `rtt`.

`ReplicationConfig` (общая для `gwe --host` и dedicated) получила поля и билдеры:
`send_budget_kbps` (умолч. 52.0), `near_fraction` (0.5), `far_rate_divisor` (2),
`idle_rate_divisor` (4), `recent_snapshots` (20), `far_position_epsilon_m` (0.02),
`coalesce_resend_snapshots` (4); методы `with_send_budget_kbps`, `with_near_fraction`,
`with_rate_divisors`, `with_recent_snapshots`, `with_far_epsilon`, `with_coalesce_resend`,
`snapshot_budget_bytes`, `near_radius`. **`gwe-app --host`** использует эти значения по
умолчанию через `NetSession::host` → `ReplicationConfig::default()`, поэтому получает
политику без правок `gwe-app`; отдельных CLI-флагов бюджета/ступеней у `gwe-app` нет
(прокидывание флагов/конфига в `gwe-app` отложено — вне разрешённых файлов 23B).

### 13.5. API и совместимость

- `HostReplication`: `client_traffic(peer) -> Option<ClientTrafficStats>`,
  `client_viewer(peer)`, `publish_seq()`; `ack_client` теперь обновляет известное
  состояние клиента по фактически отправленным записям (см. 13.2).
  `HostReplicationStats` расширена аддитивно.
- `NetSession`: `sync_client_viewers_from_players() -> usize`,
  `host_client_traffic(peer)`, `joined_peers() -> Vec<PeerId>`,
  `peer_stats(peer) -> Option<gwe_net_udp::PeerStats>`.
- Новые публичные типы в `net_app::replication`: `SendPriority`, `ClientTrafficStats`.
- Протокол/сообщения/`PROTOCOL_VERSION = 4` не менялись; существующие тесты 21C–23A
  проходят без изменения ожиданий (кроме расширенных проверок по умолчаниям).

### 13.6. Тесты

- Тесты этапа 3C плана 111 в `replication/tests/policy_23b.rs` проверяют распределение
  72 NPC по фазам при переполнении бюджета и срочные изменения вне фазы, приоритет
  редких обновлений, раздельные состояния двух клиентов при общем временном буфере
  и откат двух запоздалых отказов `Oversized` в обоих порядках.

- `gwe-net-session` (lib): **109 passed, 2 ignored** (было 102+2 в 23A). Новые тесты 23B:
  `budget_drops_low_priority_spawns_and_retries_them_after_ack` (порядок отбора/отсрочка/
  повтор после ack), `rate_tiers_send_near_full_far_half_and_far_idle_quarter` (ступени
  1/2/4 и счётчики сущностей), `unchanged_and_sub_epsilon_changes_are_not_resent_and_field_masks_are_exact`
  (подавление неизменного/под-эпсилон, точные маски `POSITION`/`HP`, квантование),
  `identical_unacknowledged_deltas_are_coalesced_then_retried` (коалесцинг полного
  снапшота и дельты, повтор через окно), `sent_history_is_bounded_and_counts_evictions`
  (лимит `SENT_HISTORY = 32`, эвикции), `loopback_eight_clients_60_npcs_stay_within_budget_and_converge`
  (8 UDP-клиентов, бюджет 24 КиБ/с, сходимость, 0 отсрочек/эвикций, ограниченные
  ретрансмиты/дропы) и `interest_viewer_follows_authoritative_player_positions`
  (в `net_app::tests`: viewer следует за `ServerPlayers`, interest-set переезжает за
  игроком). Существующие тесты гистерезиса/секторов/кодека/квантования сохранены.
- `gwe-net`: 87; `gwe-net-udp`: 39 + 35 интеграционных; `gwe-world`: 50 + 2;
  `gwe-headless`: 7 lib (3 ignored — тяжёлые замеры 4/8/16 клиентов) + 15 bin +
  3 `alife_reactions` — всё зелёное; `gwe-app` собирается (`cargo check -p gwe-app`).

### 13.7. Замеры (1000 агентов, `factory`, 600 кадров ≈ 10 с, loopback)

Методика: `dedicated_1000_agents_{four,eight,sixteen}_clients_cpu_and_traffic` (ignored;
`cargo test [-p ... --release] -p gwe-headless --lib dedicated_1000_agents -- --ignored --nocapture`),
1000 агентов, `no_nav = false`, `combat = true`, `snapshot_hz = 20`, радиус 250 м,
`send_budget_kbps = 52`; клиенты — headless-боты `NetSession` с предиктором и
синтетическим вводом (как в 23A). Трафик на клиента — по `PeerStats::bytes_sent` дельте /
время (включает транспортные заголовки, `PlayerStates` 30 Гц, ping/ack и разовый полный
снапшот). `dev`-профиль workspace уже собирает пакеты с `opt-level = 2`, поэтому
«debug»-числа близки к release.

| Прогон | Клиенты | tx/клиент (сред./макс.) | Всего tx | Тик avg / p95 / max | poll avg / p95 | players µs/тик | retrans / drops | RTT клиента | RSS до → после |
|---|---|---|---|---|---|---|---|---|---|
| 23A baseline (debug, без бюджета) | 4 | 148 КБ/с | 590 КБ/с | 4.406 / 6.943 / 14.0 мс | 789 / 1199 мкс | 577 | 3 / 0 | — | — |
| 23B debug (dev, opt2) | 4 | 49.8 КБ/с | 210.9 КБ/с | 4.514 / 7.456 / 15.704 мс | 868 / 1798 мкс | 596 | 3 / 0 | 3.8 мс | 702 → 718 МиБ |
| 23B debug (dev, opt2) | 8 | 50.1 КБ/с | 423.1 КБ/с | 5.921 / 11.296 / 25.839 мс | 1634 / 3525 мкс | 1093 | 7 / 0 | 4.9 мс | 714 → 730 МиБ |
| 23B debug (dev, opt2) | 16 | 60.6 / 61.6 КБ/с | 991.9 КБ/с | 10.374 / 21.199 / 27.450 мс | 3287 / 10631 мкс | 1858 | 7 / 8 | 9.0 мс | 739 → 755 МиБ |
| 23B release | 4 | 50.2 КБ/с | 212.8 КБ/с | 4.314 / 7.545 / 15.523 мс | 863 / 1999 мкс | 605 | 3 / 0 | 3.5 мс | 701 → 718 МиБ |
| 23B release | 8 | 51.3 КБ/с | 433.2 КБ/с | 5.153 / 8.647 / 24.969 мс | 1444 / 2744 мкс | 998 | 7 / 0 | 4.8 мс | 713 → 730 МиБ |
| 23B release | 16 | 60.1 / 61.2 КБ/с | 986.2 КБ/с | 7.873 / 16.329 / 25.688 мс | 2827 / 6330 мкс | 1793 | 7 / 8 | 9.5 мс | 742 → 755 МиБ |

Во всех прогонах 23B видно ~948 сущностей на клиента (почти весь мир в радиусе 250 м от
спавна). Число `dropped_records` в summary — отсрочки бюджетом (например, ~150 тыс. за
12 с на 4 клиентов ≈ 1.5 тыс. записей/с на клиента, т.е. заметная часть далёких
сущностей идёт не каждый снапшот и ротируется), при этом `coalesced = 0` (ack на loopback
успевают), `history_evictions = 0` (очереди не растут), память процесса растёт на
~16–18 МиБ за 10–12 с работы (RSS в таблице — рабочий набор всего процесса теста,
включая 1000 агентов и 16 клиентских предикторов; утечек/роста очередей нет).

**Соответствие целям:**

- **Трафик ≤ 32–64 КБ/с на клиента** — выполнено: 49.8–61.6 КБ/с (debug) и
  50.2–61.2 КБ/с (release) при 4/8/16 клиентах, включая `PlayerStates` и заголовки;
  суммарно на 16 клиентов ≈ 0.99 МБ/с против 590 КБ/с на 4 клиента в 23A.
- **CPU сервера ≤ 4 мс/тик (8 игроков)** — **частично**: release 8 клиентов avg
  5.15 мс (p95 8.65), 16 клиентов 7.87 мс (p95 16.3); 4 клиента 4.31 мс (p95 7.5).
  Рост к 23A (4.41 avg) объясняется не очередями/бюджетом, а ценой 8/16 клиентов:
  серверная симуляция игроков `ServerPlayers` (≈1.0 мс/тик на 8, 1.8–1.9 мс на 16),
  приём/обработка UDP (`poll` 1.4–3.3 мс) и сортировка/диффинг ~950 сущностей на
  клиента при 20 Гц на фоне 1000 агентов с навигацией и боем. Рычаги: уменьшить
  `interest_radius` (150 м вместо 250 — меньше сущностей в interest-set), поднять
  `far_rate_divisor`/`idle_rate_divisor`, снизить `snapshot_hz` (15–20) или бюджет
  (32 КиБ/с). Эти комбинации в 23B отдельно не прогонялись; бюджет 52 выбран с запасом,
  чтобы 16 клиентов с `PlayerStates` укладывались в 64 КБ/с.
- **Нет взрывов памяти/очередей** — подтверждено: `history_evictions = 0`,
  ограниченные `SENT_HISTORY`/кольцо/транспортные лимиты, RSS стабилен (+16–18 МиБ за
  прогон), payload-буферы не создаются для отложенных записей.

### 13.8. Ограничения 23B и что остаётся 23C

- Бюджет считается по оценке длины дельт репликации; `PlayerStates` (30 Гц, размер растёт
  с числом игроков), ping/ack и транспортные заголовки в него не входят — поэтому
  умолчание 52 КиБ/с, а не 64. При 16 клиентах и 1000 NPC фактический tx на клиента
  доходит до ~61–62 КБ/с.
- Полный снапшот (вход/ресинк) не ограничивается бюджетом — это разовый burst
  (~30–35 КБ при ~950 сущностях, фрагментируется транспортом); при массовом входе
  клиентов возможен пик.
- Отдельных CLI-флагов/секции для `gwe-app --host` (`near_fraction`, дивизоры и т.п.) нет:
  приложение получает умолчания `ReplicationConfig`; dedicated настраивается через
  `[server]`/`--send-budget-kbps`.
- `SectorGraph` в dedicated не заполняется (`objects_from_sim` даёт `sector = None`);
  фильтр секторов работает на уровне API и синтетических тестов.
- `dropped_records` — счётчик отсрочек, не потерь; при крошечном бюджете (< стоимости
  одной записи + заголовка) сервер не сможет отправить ничего (валидация допускает
  `send_budget_kbps >= 0`; практически разумный минимум ~8–16 КиБ/с при 20 Гц).
- 23C: кооп-сценарий на `factory`, реконнект с полным снапшотом (сейчас реконнект создаёт
  пира заново, 12.5), LAN-beacon, приёмка и отчёт волны; серверные сейвы игроков/предметов
  вне 23B.

## 14. Кооп-сценарий, реконнект и LAN-обнаружение (волна 23C)

Волна 23C закрывает хвост плана 23: повторяемый кооп-сценарий на `factory`, реконнект
клиента с восстановлением сессии в окне grace и LAN-обнаружение серверов (`GWE1` beacon).
**`PROTOCOL_VERSION` остаётся 4**: добавлены только два новых тега сообщений (16/17),
которые старые пиры v4 никогда не отправляют и не получают; рукопожатие, `ClientHello`,
`ServerWelcome`, `ServerReject` и формат всех прежних сообщений не менялись. Клиенты
`gwe.exe` сборки 915e6c2 (v4) подключаются к новому выделенному серверу без изменений
(проверено реальными прогонами, см. 14.8). `gwe-app` в этой волне не менялся — остаётся
прикладная обвязка (см. 14.9).

### 14.1. Протокол: `ResumeHello` (16) и `SessionToken` (17)

| Тег | Сообщение | Направление / канал | Полезная нагрузка |
|---|---|---|---|
| 16 | `ResumeHello { token: u64 }` | клиент → сервер, `ReliableOrdered`, перед `ClientHello` | `u64 LE token`: `0` = «выдай токен сессии» (клиент поддерживает resume), `!= 0` = «восстанови сессию по токену» |
| 17 | `SessionToken { token: u64, resumed: bool, previous_peer: PeerId }` | сервер → клиент, `ReliableOrdered`, сразу после `ServerWelcome` | `u64 LE token`, `u8 resumed`, `u16 LE previous_peer` (`PeerId::NONE` отклоняется `InvalidPeerId`) |

- Конверт v4: `ResumeHello` — 10 Б (1 версия + 1 тег + 8 токен), `SessionToken` — 13 Б.
  Декодеры отклоняют обрезанные пакеты, хвостовые байты, `previous_peer == NONE` без паник;
  fuzz-тест по тегам 16/17 (1024 мусорных пакета + все префиксы валидных).
- **Старые пиры**: v4-клиент (в т.ч. `gwe.exe` 915e6c2) не шлёт `ResumeHello` → сервер не
  шлёт ему `SessionToken`, поведение при обрыве прежнее (немедленный `leave`, без grace,
  без токена). Новый клиент к старому серверу: старый сервер пишет warn
  `net: bad message from peer: unknown message tag 16` на попытку `ResumeHello` и продолжает
  рукопожатие по `ClientHello` (совместимо, но токен не выдаётся).
- `gwe-net`: новые `NetMessage::ResumeHello`/`NetMessage::SessionToken`, структуры
  `ResumeHello`, `SessionToken`, реэкспорт из корня крейта.

### 14.2. Реконнект: серверная часть (`net_app/reconnect.rs`)

- Состояние `ReconnectState` в `NetSession` (как `Wave22c`): окно `grace` (по умолчанию
  **45 с**, `[server] reconnect_grace_s`, `0` = выключено; максимум 600 с), таблица
  `grace_entries` (`token`, `name`, старый `peer`, `disconnected_at`, `deadline`), карты
  `pending_resume` (токен из `ResumeHello` до `ClientHello`) и `client_tokens`
  (присоединённые пиры с токеном), `SplitMix64`-генератор ненулевых токенов (сид —
  время+pid).
- **Выдача токена**: клиент шлёт `ResumeHello{0}`; при успешном `ClientHello` сервер выдаёт
  токен (`SessionToken{token, resumed:false, previous_peer:SERVER}`), пишет
  `net: client 'X' resume token issued` (debug/info) и помнит `peer -> token`.
- **Обрыв** (`NetEvent::Disconnected` или `NetMessage::Disconnect`) для пира с токеном при
  `grace > 0`: пир убирается из `clients`, его replication-состояние сбрасывается
  (`host_rep.client_left`), очередь интентов чистится, RTT-записи удаляются, но
  **авторитетное состояние игрока (`ServerPlayers`) и интенты (`ServerAuthority`: ammo,
  reload-таймер, токены, последний `seq`, инвентарь, `taken_by` предметов) сохраняются**, а
  `leave_count` не растёт и деспавн не рассылается. Лог:
  `net: client 'X' disconnected (peer P, <reason>); holding session for 45 s (token 0x...)`.
  Пир без токена (старый клиент) уходит прежним немедленным путём.
- **Слот**: записи grace занимают слот в `max_clients` (новый клиент при заполненных
  слотах получает `ServerFull`), а резюмирующий клиент проходит проверку вместимости по
  своему токену.
- **Возобновление** (`ResumeHello{token}` → `ClientHello` проходит проверку уровня):
  `ServerAuthority::resume_peer(old,new)` + `ServerPlayers::move_peer(old,new)` переносят
  состояние (при смене `PeerId`), `ServerItems::rename_peer` перекладывает инвентарь и
  `taken_by`; пир снова добавляется в `clients`, replication-состояние создаётся заново
  (`host_rep.client_joined`) → следующая публикация идёт **полным снапшотом**
  (`base_tick == 0`) — принудительный полный ресинк; `ServerWelcome` с новым `peer`, затем
  `SessionToken{token, resumed:true, previous_peer}`. Логи:
  `net: client 'X' resumed (peer old -> new, token 0x..., held 0.12 s, full resync)`,
  `net: session resumed (previous peer old, token 0x...)` на клиенте.
- **Поздние/дублирующие пакеты старой сессии**: сохранённые `last_seq` интентов и
  `last_accepted_seq` ввода отсекают повторы (интент → `IntentReject(Duplicate)`, ввод →
  `inputs_stale`), состояние/урон/патроны не дублируются. Старый транспортный пир
  отключён; занятый токен активного пира отвергается `ServerReject(Other,
  "session resume token is already active")`.
- **Истечение grace** (таймер в `host_timers`): запись удаляется, выполняется обычный
  выход — `server.remove_peer`, `authority.peer_left`, `leave_count += 1`, деспавн
  следующим `PlayerStates`, лог `net: client 'X' left (peer P, reconnect grace expired)`.
  Неизвестный/истёкший токен в `ResumeHello` → обычный свежий join с новым токеном
  (`resumed:false`), полный спавн (позиция спавна, `MAX_AMMO=30`, пустой инвентарь).
- **Коллизия `PeerId`**: транспорт выдаёт минимальный свободный id, поэтому новый клиент
  может занять id удерживаемого пира. Тогда удерживаемое состояние «паркуется» под
  свободный высокий peer id (`0xFFFE` вниз, `ServerPlayers::move_peer` +
  `ServerAuthority::resume_peer`), запись grace обновляет `peer`, а не-присоединённые
  (parked/grace) пиры **не попадают в `PlayerStates`** (`host_broadcast_players` шлёт только
  `PeerId::SERVER` + присоединённых) — клиенты не видят «призраков».
- Публичный API: `NetSession::set_reconnect_grace(Duration)`, `reconnect_grace()`,
  `reconnect_stats() -> ReconnectStats { tokens_issued, resumed, expired, rejected,
  active_grace }`, `peer_session_token(peer) -> Option<u64>`; клиентская половина:
  `enable_session_resume()`, `resume_with_token(token)`, `session_token()`,
  `resumed_from_peer()`; методы слоёв: `ServerPlayers::move_peer(old,new)`,
  `ServerAuthority::resume_peer(old,new)`, `ServerItems::rename_peer(old,new)`.

### 14.3. Реконнект: клиентская половина и ограничение `gwe-app`

- `NetSession` клиента при `enable_session_resume()` шлёт `ResumeHello{0}` перед каждым
  `ClientHello` (и при повторе hello/500 мс); при `resume_with_token(token)` — `ResumeHello{
  token}`. Полученный `SessionToken` сохраняется (`session_token()`), при `resumed:true`
  фиксируется `resumed_from_peer()` и лог `net: session resumed (...)`.
- Автоматического переподключения внутри одного `NetSession` нет (как и в 21C): при потере
  хоста клиент по-прежнему завершается с фатальной ошибкой. Сценарий «дроп → реконнект»
  выполняет приложение: сохранить `session_token()`, создать новый `NetSession` и вызвать
  `resume_with_token(token)` в пределах grace. В `gwe-app` (вне разрешённых файлов 23C)
  эта обвязка **не сделана**: оконный клиент не запрашивает токен и не переподключается
  (остаётся шагом приложения, см. 14.9).

### 14.4. LAN-обнаружение: beacon `GWE1` и API `net_app::discovery`

Beacon (UDP, little-endian, максимум `MAX_BEACON_BYTES = 320`, типовой размер **51 Б** для
`gwe-dedicated`/`factory`):

| Смещение | Размер | Поле |
|---|---|---|
| 0 | 4 | magic `GWE1` |
| 4 | 1 | версия формата beacon (`BEACON_VERSION = 1`) |
| 5 | 2 | протокол (`gwe_net::PROTOCOL_VERSION = 4`) |
| 7 | 2 | игровой UDP-порт сервера (`1..=65535`) |
| 9 | 2 | `max_clients` (`1..=64`) |
| 11 | 2 | игроков сейчас (`0..=max_clients`) |
| 13 | 8 | `level_hash` — combined-хеш `LevelIdentity::combined_hash()` |
| 21 | 8 | `instance` — id экземпляра сервера (меняется при рестарте; ключ дедупа) |
| 29 | varint+bytes | имя сервера (UTF-8, 1..=128 Б, без control-символов) |
| .. | varint+bytes | имя уровня (UTF-8, 1..=128 Б, без control и `/`, `\`, `.`, `..`) |

- **Передатчик** `LanBeacon` (`net_app::discovery`): bind `0.0.0.0:0`, `SO_BROADCAST`,
  non-blocking; `tick(beacon, now_ms, interval_ms)` (интервал по умолчанию 1 Гц,
  `DEFAULT_BEACON_INTERVAL_MS = 1000`) отправляет закодированный beacon на
  **`127.0.0.1:<lan_port>`** и **`255.255.255.255:<lan_port>`** (loopback первым — для
  локального обнаружения на той же машине; широковещательный пакет доставляется локальным
  слушателям через LAN-IP интерфейса). Ошибка одного адреса не роняет второй; оба
  адреса считаются в `sent/bytes/errors`.
- **Конфиг выделенного сервера** (`<root>/appdata/mp_server.ltx`, `[server]`):
  `lan_beacon` (`true/false/1/0/yes/no/on/off`, по умолчанию **false** — согласованное
  безопасное умолчание: широковещание включается только явным согласием),
  `lan_port` (`1..=65535`, по умолчанию **27016**). CLI: `--lan-beacon` / `--no-lan-beacon`
  и `--lan-port N`. При `lan_beacon = false` сокет и таймер не создаются: в тике сервера
  только проверка `Option` (см. замер 14.7), в summary `lan_beacon off port=27016 beacon_tx=0 B(0)`.
  При включении сервер пишет `dedicated: LAN beacon enabled on udp <port> (broadcast
  255.255.255.255 + loopback 127.0.0.1, 51 B, 1000 ms interval, advertised port <game port>)`;
  в beacon подставляется актуальное число игроков (joined clients), реальный игровой порт
  (в т.ч. эфемерный при `--port 0`) и `level_hash` из handshake-отпечатка.
- **Приёмник** `LanDiscovery` (`net_app::discovery`): bind `0.0.0.0:<lan_port>`,
  non-blocking, `poll(now_ms)` читает до `MAX_PACKETS_PER_POLL = 256` датаграмм, строго
  валидирует `Beacon::decode` (magic/версия/протокол/размеры/тексты/`players <=
  max_clients`/`port != 0`/`max_clients 1..=64`; ошибки — `BeaconError`, без паник и без
  аллокаций по непроверенным счётчикам), rate-limit **16 пакетов/с на IP источника**
  (`RATE_LIMIT_PER_SEC`, окно 1 с), дедуп по `(instance, advertised port)` (один сервер,
  видимый через LAN-IP и loopback, — одна запись; для `addr` предпочитается loopback,
  иначе LAN-IP), потолок `MAX_SERVERS = 64`, TTL `DEFAULT_TTL_MS = 3000` мс (запись
  истекает без beacon'ов; `servers(now_ms)` чистит и возвращает список, сортировка по
  `addr`), счётчики `DiscoveryStats { packets, valid, invalid, ignored_protocol,
  rate_limited, deduped, expired, overflow, servers }`. `discover(lan_port, timeout)` —
  блокирующая обёртка (bind + poll до таймаута, пустой список — не ошибка). `LanServer {
  addr, beacon, source, first_seen_ms, last_seen_ms, updates }`, `age_ms(now_ms)`.
- **CLI-проба**: `gwe-headless --lan-discover [--lan-port N] [--lan-timeout-ms N]`
  (таймаут 1..=60000, по умолчанию 2000 мс; несовместимо с `--dedicated`; `--lan-port`
  допустим только с `--dedicated` или `--lan-discover`). Реализация — `dedicated/lan.rs`
  (`run_lan_discover`): печатает `lan-discover: listening on 0.0.0.0:<port> for <ms> ms
  (expected protocol v4)`, по каждому найденному серверу `lan-discover: server '<name>' at
  <addr> level '<lvl>' players P/M protocol 4 hash 0x... instance 0x... (age N ms)` и итог
  `lan-discover: N server(s) found in T ms | packets ... valid ... invalid ...
  ignored_protocol ... rate_limited ... deduped ... expired ... overflow ...`.

### 14.5. Конфиг `[server]` и CLI (новое в 23C)

| Ключ `[server]` | Допустимо | Умолч. | CLI |
|---|---|---|---|
| `reconnect_grace_s` | `0..=600` с (`0` = выкл.) | 45 | `--reconnect-grace-s N` |
| `lan_beacon` | bool (`true/false/1/0/yes/no/on/off`) | **false** (opt-in) | `--lan-beacon` / `--no-lan-beacon` |
| `lan_port` | `1..=65535` | 27016 | `--lan-port N` (dedicated или `--lan-discover`) |

Новые режимные флаги `gwe-headless`: `--lan-discover`, `--lan-timeout-ms N` (требует
`--lan-discover`). Валидация значений — как раньше, код выхода 2 с понятной причиной;
`--reconnect-grace-s/--lan-beacon/--lan-port` без `--dedicated` отклоняются
(`... requires --dedicated`), `--lan-discover` + `--dedicated` — ошибка. Строка настроек
`dedicated: ...` и `dedicated: summary` дополнены `reconnect grace=45s resumed=0 expired=0`
и `lan_beacon off|on port=... beacon_tx=<B>(<datagrams>)`; в логе старта —
`dedicated: reconnect grace N s (...)`.

### 14.6. Кооп-сценарий и образец `samples/mods/mp_coop`

- **`samples/mods/mp_coop/main.lua`** (копируется в `<root>/gamedata/scripts/mp_coop/main.lua`):
  клиентский образец под сценарий — RPC `coop_ready` (клиент раз в ~3 сим-секунды) →
  хост отвечает `coop_ack`; `coop_state` → `coop_state_report` (ростер/счётчики);
  `coop_chat` (лог + именованное событие `coop_chat`); подписки на `net_damage`,
  `net_death`, `net_item_picked`, `net_sound`, `net_anim_event`, `net_intent_rejected`;
  экран `mp_coop` со строкой статуса (`sim_tick`, раз в ~5 с). Использует только
  существующий `gwe.net.*` API (без изменений `gwe-lua-api`, `docs/lua_api*.md` не
  менялись). Без сети модуль инертен.
- **Интеграционный сценарий** `gwe-headless/src/dedicated/tests/coop.rs`:
  `dedicated_coop_factory_scenario_consistency` — выделенный сервер на `factory` (64 агента,
  `--no-nav`, `--combat`, `--net-demo-item`), 2 клиента `NetSession` с предиктором (общий
  Lua-мост `SharedNet` установлен на хосте и обоих клиентах), детерминированные
  синтетические инпуты (190 кадров + 25 дренажных тиков): Bob с позиции с LOS (1 м)
  стреляет по NPC каждые 22 кадра (~330 мс > КД 250 мс) до смерти; Alice идёт
  (`step_local_player`), подбирает `medkit` в радиусе 3.5 м, шлёт `coop_ready`; хост
  отвечает `coop_ack`; проверяются события у обоих (5 damage, 1 death, 1 pickup, 5 sound —
  12 событий, 6 пакетов), согласованность реплик убитого NPC (одинаковые позиция/HP/флаги),
  6 принятых интентов (5 fire + 1 pickup, урон 100, 1 смерть), полные снапшоты на входе,
  счётчики summary. Второй тест `dedicated_factory_reconnect_resumes_then_fresh_after_grace`
  — реконнект на выделенном сервере (см. 14.7). Оба теста пропускаются без
  `D:\Games\GlobalWarRust`.
- **Реальный прогон** (инструкция): см. 14.8; для оконного/headless клиента `gwe.exe`
  достаточно `--connect 127.0.0.1:<port> --ui-lua mp_coop --play --net-auto-move
  --net-script "pickup:nearest"` (старый бинарник v4 работает).

### 14.7. Тесты и замеры

- `cargo test -p gwe-net --lib`: **89 passed** (было 87; +2: `resume_messages_roundtrip_and_
  validate_peer`, `resume_messages_reject_truncated_trailing_and_hostile_packets`), doctest 1.
- `cargo test -p gwe-net-udp --tests`: **39 lib** + **35 интеграционных** (clients 2, echo 3,
  garbage 5, loss 2, perf 3, reorder 2, review_fixes 13, timeouts 5) + doctest 1 — все
  зелёные; транспорт не менялся.
- `cargo test -p gwe-net-session --lib`: **120 passed, 2 ignored** (было 109+2; +11:
  `net_app::reconnect::tests` — 5: `resume_within_grace_restores_player_authority_inventory_
  and_full_snapshot`, `reconnect_after_grace_is_a_fresh_join_with_full_spawn`,
  `duplicate_active_token_is_rejected_and_original_stays_connected`,
  `clients_without_resume_and_zero_grace_leave_immediately`,
  `resume_rekeys_state_when_the_transport_assigns_a_new_peer_id`;
  `net_app::discovery::tests` — 6: `beacon_encode_decode_roundtrip_and_typical_size`,
  `beacon_rejects_hostile_truncated_and_trailing_packets` (+4096 fuzz-итераций),
  `discovery_finds_local_beacon_dedups_and_expires_by_ttl`,
  `blocking_discover_finds_beaconing_server_within_timeout`,
  `discovery_rate_limits_sources_and_ignores_hostile_or_foreign_beacons`,
  `disabled_beacon_branch_is_zero_overhead`).
- `cargo test -p gwe-headless --lib`: **9 passed, 3 ignored** (было 7+3; +2 `coop`),
  `--bin gwe-headless`: **16 passed** (было 15; +`parses_wave_23c_lan_and_reconnect_flags`),
  `--test alife_reactions`: **3 passed**; `--lib` конфиг-тесты дополнены ключами
  `reconnect_grace_s=90/lan_beacon=yes/lan_port=27020`, CLI-переопределениями и отказом
  плохих значений (`0`, `601`, `-1`, `soon`, `maybe`, `70000`, `abc`).
- **Замеры реконнекта** (loopback, `test_scene`, grace 5 с; и выделенный сервер `factory`,
  grace 5 с):
  - дроп → восстановление сессии: **2.5 мс** (unit-тест, peer 1→1) и **3.6 мс**
    (dedicated-тест, peer 1→1; при занятом старом id `resume_rekeys...` переносит
    состояние на новый peer); позиция игрока, патроны (29), инвентарь (`medkit`),
    `taken_by` восстановлены; следующий снапшот — полный (`full_snapshots +1`);
    повтор `seq 1` отвергнут `Duplicate` (патроны не изменились), `seq 2` принят; после
    истечения grace (120 мс) `expired=1, leaves=1`, тот же токен даёт свежий join
    (`resumed=false`, новый токен, `MAX_AMMO=30`, позиция спавна).
- **Замеры кооп-сценария** (`factory`, 64 агента, 190 кадров + дрейн = 218 тиков, 7.41 с
  вместе с загрузкой): у каждого клиента 1 полный + 57 дельт-снапшотов
  (`full_snapshots 1, deltas_applied 57, spawns_applied 57`, у Bob `despawns_applied 19` —
  выпадение из interest-set), 12 событий (`damage 5, death 1, picked 1, sounds 5,
  anim 0, unknown 0`), 0 отказов; цель (NPC 0) в обеих репликах идентична:
  `position [-214.32813, 7.125, -36.78125], hp 0.0, flags 0`; сервер: 6 интентов
  принято (`fire 5, pickup 1`), `dmg 100.0, kills 1`, 12 событий в 6 пакетах, 116
  снапшотов (full 2, spawns 114, despawns 19, rate_skipped 1197, drops 0), tx 106 415 Б /
  rx 19 118 Б за 7.41 с (≈ **14.0 КБ/с tx**, 2.5 КБ/с rx на 2 клиентов; с учётом
  `PlayerStates` и 64 агентов), `players ticks 202 avg 120.8 мкс/тик`, тик сервера avg
  **1.060 мс** (p95 2.024, max 5.729), `poll` avg 161.8 мкс (p95 314.7).
- **Замеры LAN-beacon**:
  - размер пакета **51 Б** (типовой `gwe-dedicated`/`factory`; лимит 320 Б);
  - частота **1 Гц × 2 адреса** (loopback + broadcast) = **2 датаграммы/с, 102 Б/с**
    полезной нагрузки (реальный прогон 12 с: `beacon_tx=1224 B(24)` в summary);
  - `--lan-discover --lan-port 27116 --lan-timeout-ms 1500` при работающем dedicated:
    найден 1 сервер (`'gwe-dedicated' at 127.0.0.1:27160 level 'factory' players 0/3
    protocol 4 hash 0xf00acd6d00536926 instance 0x848a0e440ad56604`), `packets 2 valid 1
    deduped 1`, 1504 мс; без сервера: `0 server(s) found in 1500 ms | packets 0`;
  - при выключенном beacon: ветка `Option::None` — **0.39 нс/итерация**, включённый
    `tick()` не по расписанию — **1.5 нс/вызов**; сокет/таймер не создаются, в summary
    `beacon_tx=0 B(0)`.

### 14.8. Реальные прогоны (новый `gwe-headless` + старые `gwe.exe` 915e6c2)

Оверлей-корень в scratch: junction'ы на `gamedata/*` реального `D:\Games\GlobalWarRust`
(кроме `scripts` — там junction'ы подпапок + скопированные `samples/mods/mp_coop` и
`mp_demo`), пустой `appdata`; сервер — `gwe-headless.exe` из dev-сборки 23C, клиенты —
`D:\Games\gwe-targets\main\release\gwe.exe` (v4, сборка 915e6c2, без изменений).

1. **Beacon + 2 клиента**: сервер `--dedicated --root <ov> --level factory --port 27160
   --max-clients 3 --sim-agents 64 --no-nav --combat --net-demo-item --lua mp_coop
   --lan-beacon --lan-port 27116 --frames 720` (14.84 с); `--lan-discover` (1504 мс) нашёл
   сервер (51 Б, 2 пакета, дедуп 1); клиенты `Alice`/`Bob` (`--connect 127.0.0.1:27160
   --headless --play --sim --sim-agents 64 --ui-lua mp_coop --net-auto-move --frames 480/450`)
   подключились: `net: client 'Bob' joined (peer 2)`, `net: client 'Alice' joined (peer 1)`;
   оба получили полный снапшот (231 снапшот, full 2); `mp_coop` RPC работал через Lua-мост
   (`lua rpc=4 events=3` на сервере, у клиентов `rpc tx 1 rx 1` / `2 rx 2`); интенты
   `fire:nearest` отклонены `blocked` (нет LOS из закрытого спавна dedicated на `factory` —
   известное ограничение 23A), `pickup` — `out-of-range` (5.2 м: клиент уже отошёл
   `--net-auto-move` до `wait:900`). Сервер: `joins=2 leaves=0 rejects=0`, tx 279 376 Б /
   rx 58 023 Б (18.4/3.8 КБ/с), тик avg 1.652 мс (p95 3.405), poll avg 431 мкс.
2. **Pickup-сценарий** (скрипт `pickup:nearest` сразу): сервер port 27161, `--frames 420`
   (9.92 с), 2 клиента (300/280 кадров). `intents recv=1 accepted=1 rejected=0 [pickup=1]`,
   `items 1 (taken 1)`, `events tx=1 in 1 packet`, оба клиента получили
   `events rx 1 [pickup 1]`, у Alice `script 1/1`; `lua rpc=2 events=1`; 120 снапшотов
   (full 2, spawns 114, despawns 2 — despawn подобранного предмета); tx 138 029 Б / rx
   29 784 Б (13.6/2.9 КБ/с), тик avg 1.239 мс (p95 1.771, max 70.7 — первый тик), poll avg
   232 мкс; `reconnect grace=45s resumed=0 expired=0 | lan_beacon off port=27016 beacon_tx=0 B(0)`.
3. **Совместимость**: старый `gwe.exe` v4 не шлёт `ResumeHello` и не получает
   `SessionToken` — в логах клиентов нет предупреждений о неизвестных тегах; сервер
   работает в прежнем режиме (без токена — немедленный leave). Новый клиент к старому
   серверу не проверялся процессно (старый `gwe-app` — только клиент/хост 21C; см. 14.9).

### 14.9. Ограничения 23C и оставшаяся обвязка `gwe-app`

- `gwe-app` не менялся (вне разрешённых файлов): оконный клиент не запрашивает токен
  (`enable_session_resume`), не сохраняет его и не переподключается после разрыва (сейчас
  фатальная ошибка и выход); хост приложения не пробрасывает `[server]`-ключи
  `reconnect_grace_s`/`lan_beacon`/`lan_port` (они относятся к `[server]` выделенного
  сервера; `NetSession` API доступен и для `gwe --host` — `set_reconnect_grace` работает
  по умолчанию 45 с для клиентов, запросивших токен). LAN-список серверов в меню/UI и
  горячая клавиша/флаг обнаружения в `gwe` не добавлены — есть API `LanDiscovery`/
  `discover` и CLI-проба `gwe-headless --lan-discover --lan-port N`; подключение к
  найденному серверу — обычным `gwe --connect <addr>`.
- Автоматического реконнекта в пределах одного `NetSession` нет (см. 14.3); токен живёт
  только в памяти процесса клиента.
- Токен не криптостойкий (SplitMix64 от времени/pid), аутентификации/шифрования нет —
  LAN-доверие, как в X-Ray; занятый токен активного пира отвергается, но подбор токена
  теоретически возможен на доверенной LAN.
- `ServerPlayers::move_peer` переносит контроллер и очередь ввода; при смене `PeerId`
  (`old != new`) удерживаемый пир паркуется под высокий id и не публикуется в
  `PlayerStates` до резюма/истечения grace.
- `lan_beacon` по умолчанию **выключен** (opt-in); при включении широковещание идёт на
  `255.255.255.255` (без multicast и без выбора интерфейса), discovery слушает
  `0.0.0.0:<lan_port>` (один слушатель на машину без `SO_REUSEADDR`: параллельные
  discovery-процессы на одном порту конфликтуют).
- Замеры 23C сняты в dev/test-профиле (opt-level 2 в workspace dev); release-прогон
  выделенного сервера 23C не выполнялся (release-клиенты `gwe.exe` 915e6c2 использованы
  только для совместимости).

### 14.10. Реконнект после загрузки сейва (44E)

Сейв сервера (`--save <slot>`, `GWESAVE`, см. 12.5) хранит удерживаемые reconnect-сессии:
grace-записи — с остатком окна, присоединённые клиенты с токеном (`ResumeHello`) — с полным
окном `[server] reconnect_grace_s`. После `--load <slot>` `NetSession::apply_server_sections`
ставит их обратно в reconnect-таблицу (остаток урезается до текущего окна; `0` — grace
выключен, сохранённые игроки отбрасываются, предметы остаются `taken`). Дальше работает
штатный механизм 23C: клиент с сохранённым токеном (`resume_with_token`) в пределах окна
резюмирует сессию — восстановленные позиция/патроны/инвентарь и полный базовый ресинк;
свежий клиент спавнится заново, удерживаемое состояние паркуется на высокий peer id. Игроки
без токена (старые v4-клиенты, не запрашивавшие resume) при загрузке отбрасываются.
Проверено тестами `dedicated::tests::save::dedicated_save_slot_players_items_intents_and_resume_after_load`
(сохранённый токен после `--load` резюмирует позицию `moved`, патроны 29, инвентарь
`medkit×1`, полный снапшот; повтор `seq 1` → `duplicate`, повторный pickup → отказ) и
`dedicated_save_load_without_grace_drops_players_but_keeps_items`.
<a id="n1-n2"></a>

## 15. План 53 N1/N2: диагностика, предел транспорта, части полного снимка и политика загрузки

Протокол поднят **4 → 5** (`PROTOCOL_VERSION = 5`, `crates/gwe-net/src/types.rs`).

### 15.1. Сообщения и формат (протокол v5)

| Тег | Сообщение | Канал | Полезная нагрузка |
|---:|---|---|---|
| 18 | `SnapshotPart` (`gwe_net::messages::SnapshotPart`) | `ReliableUnordered`, server → client | `build_id: u64` (LE), `tick` varint, `part_index` varint, `part_count` varint, `total_bytes` varint, `total_spawns` varint, `checksum: u64` (LE), `spawn_count` varint, `SpawnRecord[]` |

- `build_id` — монотонный номер сборки полного снимка на хосте (новый на каждую сборку;
  части старой сборки отбрасываются), `total_bytes` — сумма фактических размеров
  закодированных конвертов всех частей сборки, `total_spawns` — число записей спавна,
  `checksum` — FNV-1a 64 канонического кодирования списка `SpawnRecord`
  (`gwe_net::replication::spawns_checksum`).
- Пределы декодера: `MAX_SNAPSHOT_PARTS = 1024`, `part_index < part_count`, `total_spawns`
  и `spawn_count ≤ MAX_SPAWNS = 4096`, `total_bytes ≤ MAX_SNAPSHOT_TOTAL_BYTES = 4 MiB`,
  каждое `SpawnRecord` — обычная валидация id/маски.
- Реестр сообщений (`gwe-net/src/registry.rs`) дополнен строкой `snapshot_part` (тег 18,
  схема `snapshot_part.v1`); всего 18 тегов.
- Небольшой полный снимок (закодированный конверт ≤ лимита транспорта) по-прежнему
  уходит одним `Delta` (тег 7, `header.base_tick == 0`).

### 15.2. Разбиение полного снимка (N2)

- Лимит — `ReplicationConfig::max_payload_bytes` (по умолчанию `37 440 = 32 × 1170`,
  фактическое значение `Transport::max_payload()`, выставляется `NetSession` при старте).
- Хост кодирует полный снимок целиком (`NetMessage::Delta::encode_envelope`). Если размер
  конверта ≤ лимита — один `Delta`. Иначе `split_full_snapshot` жадно группирует
  `SpawnRecord` по **фактическим** длинам кодирования записей с учётом заголовка части и
  конверта (консервативный резерв максимальных varint-ширин), затем вычисляет точные
  размеры конвертов частей, подбирает `total_bytes` (сумма равна фактической), проверяет
  каждую часть ≤ лимита и `part_count ≤ 1024`. Если даже одна запись не помещается в часть
  (крошечный лимит), хост логирует WARN и отправляет неразбитый `Delta` — отказ транспорта
  учитывается счётчиками N1.
- Клиент (`ClientReplication`) собирает части **в стороне от живой реплики**
  (`SnapshotAssembly` в `replica.rs`): одна активная сборка, до 1024 частей, ≤ 4096 записей,
  ≤ 4 MiB; лимит времени `ASSEMBLY_TIMEOUT_MS = 5000` мс (`expire_assembly` вызывается в
  `NetSession::poll` и при каждом сообщении). Дубликат индекса игнорируется
  (`duplicate_parts`), старая сборка/тик — `stale_parts`, части не по порядку —
  `reordered_parts`. После прихода всех частей сверяются `received_bytes == total_bytes`,
  `received_spawns == total_spawns`, порядок id строго возрастает и `checksum`; только затем
  полный `SnapshotDelta` применяется атомарно (`DeltaReplica::apply`), после чего клиент
  шлёт `SnapshotAck { tick }`. Неполная/битая сборка не меняет реплику и базу, при
  таймауте/несоответствии клиент шлёт `SnapshotRequest` (resync).
- Поведение до ACK: пока сборка не завершена, инкрементальные дельты игнорируются
  (`deltas_during_assembly`), хост до подтверждения базы продолжает слать только полный
  снимок (повторы ограничены коалесцингом/защитой N1); `SnapshotAck` отклонённого
  (rejected) снимка базу не двигает. Реконнект/`request_full` создают новую сборку с новым
  `build_id`; части прежней сборки после подтверждённой базы отбрасываются как stale.

Реальные размеры (тест `n1_n2`, 37440 Б, объекты `KIND_NPC`, видны все):

| Видимых объектов | Разбиение | Частей | Размеры конвертов, Б | Всего, Б |
|---:|---|---:|---|---:|
| 950 | нет (один `Delta`) | 1 | 32 248 | 32 248 |
| 1250 | да | 2 | 37 402 + 5 308 | 42 710 |
| 4096 | да | 4 | 37 402 + 37 410 + 37 409 + 30 067 | 142 288 |

### 15.3. Счётчики и защита N1

- `HostReplicationStats` (и `ClientTrafficStats`): этапы разделены —
  `formatted_snapshots` / `formatted_parts` (сформировано, старые `snapshots_sent`,
  `full_snapshots_sent`, `deltas_sent`, `bytes_sent` = оценка этапа формирования),
  `messages_accepted` / `snapshots_accepted` / `envelope_bytes_accepted` (принято
  транспортом; байты — реальные размеры конвертов, переданные из точки отправки),
  `snapshots_confirmed` (подтверждено ACK, база сдвинута), `send_failures`,
  `oversized_failures`, `retries`, `sends_suppressed`, `time_without_base_ms`,
  `max_without_base_ms`. Время без базы: `HostReplication::client_without_base_ms(peer)`
  (живое ожидание), суммарно/максимум в статистике.
- `NetSession::replicate_tick` кодирует каждый исходящий конверт один раз, сравнивает длину
  с `transport.max_payload()` и вызывает `HostReplication::note_send_result(peer, tick,
  part_index, SendOutcome)`. При отказе (в т.ч. `TransportError::PayloadTooLarge`) запись
  снимка помечается `rejected`: `last_sent` откатывается, ACK такого тика базу не двигает,
  повтор того же содержимого возможен только после окна коалесцинга; после
  `MAX_SEND_ATTEMPTS = 8` подряд одинаковых отказов повторы приостанавливаются
  (`sends_suppressed`) до смены содержимого или resync; первая ошибка — WARN, блокировка —
  ERROR с размерами/лимитом. Бесконечного цикла одного сверхбольшого сообщения без
  диагностики нет.
- API диагностики: `NetSession::host_replication_stats()`,
  `host_client_traffic(peer)`, `client_replication_stats()`,
  `replication_payload_limit()`, `host_client_without_base_ms(peer)`,
  `replication_diagnostics_line()`; `HostReplication::max_payload()`/`set_max_payload()`.
- Граница лимита проверена: `gwe-net-udp` тест
  `default_payload_limit_accepts_exact_limit_and_refuses_one_byte_over` (37440 принят,
  37441 → `PayloadTooLarge`), тесты `n1_n2` — граница размера конверта ±1 байт и отказ
  транспорта с ограничением повторов.

### 15.4. Политика локальной загрузки (N1/N5-предварительно)

- Централизованная проверка `save_app::load::check_local_load_allowed()` в
  `crates/gwe-app/src/save_app/load.rs`: при активной сетевой сессии (хост или клиент,
  реестр активных `NetSession` в `gwe_net_session::net_app::network_session_active`)
  `load_slot` сразу возвращает ошибку `LOAD_REFUSED_NETWORK_SESSION` до чтения файла и
  изменения мира/соединения.
- Все локальные точки входа окна идут через `load_slot`: F9 (`save_ui::quick_load`), меню
  сохранений (`save_ui::apply_menu_action`), консоль `load` (`save_app::console_load`),
  старт `--load` (`main.rs`); отдельных обходных вызовов нет. Dedicated-загрузка серверных
  секций (`gwe-headless --dedicated --load`) не затронута.
- Проверено тестами `save_app::load::tests`: отказ при активном хосте и клиенте; сценарий
  4200 → 600 (сейв на тике 4201, живой мир 600): одиночная загрузка без сессии
  восстанавливает 4201, при активной сессии отказ, тик/снимок мира не меняются,
  репликация продолжается (клиент получает последующее перемещение); dedicated-тесты
  сейвов не менялись.

### 15.5. Тесты и ограничения

- `gwe-net`: 90 lib + 6 registry и др. — зелёные (включая roundtrip/лимиты `SnapshotPart`);
  `gwe-net-udp`: lib + интеграционные — зелёные; `gwe-net-session`: 146 passed, 2 ignored
  (реальные level-тесты), 0 failed.
- Ограничение N2: дельты по-прежнему не разбиваются (при `send_budget_kbps = 0` дельта
  больше лимита будет отклонена транспортом и учтена защитой N1); полный снимок ограничен
  `MAX_SNAPSHOT_PARTS = 1024` частями / 4 MiB.
- Следующие шаги плана 53: **N3** — темп сервера и независимые боты; **N4** — стоимость
  рассылки; **N5** — авторитетный reset со сменой эпохи (очистка истории/прогнозов/команд,
  новый полный снимок, фильтрация опоздавших пакетов); до него действует ограничение
  локальной загрузки при активной сессии. §7.2 (источник NPC на клиенте, V4) и §7.3 не
  входили в эту задачу.
### Повторная отправка при перегрузке очереди NPC

При распределении отправок NPC по фазам сервер разрешает запись вне её обычной фазы, если с момента повышения приоритета до `Waiting` прошло ещё два интервала повышения. При 20 публикациях в секунду это 12 публикаций сверх срока. Минимальный интервал между отправками одного объекта, приоритет критических событий и квота клиента сохраняются. Подтверждение пакета по-прежнему необходимо для обновления базы дельты. См. тест `crowded_idle_pose_retries_after_a_critical_update_takes_its_slot` и [замеры](../plans/111-remaining-work-roadmap.md#stage3final).
