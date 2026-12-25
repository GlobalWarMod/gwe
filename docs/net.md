# Сеть GWE: сессия хост/клиент (волна 21C, D27)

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
- Мир пока **не репликуется** (это волна 22): сессия = handshake + join/leave + heartbeat +
  статус. `--host`/`--connect` не меняют симуляцию, рендер и бюджеты кадра; без этих флагов
  сессия не создаётся вовсе.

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
net: status host (listening) | peers 1/4 | rtt 0.07 ms | pps tx 2.0 rx 2.0 | drops 0 | bytes tx ... rx ... | level 'factory'
net: status client (connected) | peers 1/1 | rtt 0.07 ms | pps tx 2.0 rx 2.0 | drops 0 | bytes tx ... rx ... | level 'factory'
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
  и в `--exec "net"`.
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
