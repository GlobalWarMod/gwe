# Сеть GWE: сессия хост/клиент (волна 21C, D27) и репликация объектов (волна 22A)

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

| поле | файлы под `<root>/gamedata` |
|---|---|
| `geom_hash` | `levels/<level>/level.geom` |
| `cform_hash` | `levels/<level>/level.cform` |
| `configs_hash` | `levels/<level>/level.ltx` + `configs/system.ltx` (одним хешем) |

`level_fingerprint(root, level) -> Result<(String name, u64 hash), String>` — обёртка
`(имя уровня, combined_hash = FNV(configs_hash ‖ geom_hash ‖ cform_hash))`. Отсутствующий файл —
ошибка с полным путём (`level 'nope': cannot read ...\level.geom: ...`), недопустимое имя уровня
(`..`, `/`, `\`) — `invalid level name`. При старте `--host`/`--connect` без `--test-scene`
отпечаток считается по загруженному уровню (тот же, что выбрал `level::load_with_options`);
ошибка отпечатка = `error: net: ...` и выход с кодом 2. `--test-scene` использует константный
`LevelIdentity::test_scene()` (`test_scene`, три фиксированных хеша) — сеть можно проверять без
ресурсов уровня.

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
