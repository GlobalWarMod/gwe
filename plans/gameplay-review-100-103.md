# Проверка игровых подсистем GWE, планы 100–103

> **Статус на 28.12.2026 — Частично реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> Выполнена часть первой волны 100 и 101 по жизненному циклу сервера, Sim v4 и ALife. Для 102 и 103 есть результаты ревью и экспериментов.
>
> **Осталось**
>
> Довести игровые этапы 102 и 103. Проверить маршрут с дверью, стаей, переходом A → B → A, потерей связи и сбоем. Провести 100 циклов с измерениями.
>
> Проверено по [`headless/dedicated/server.rs:524`](../crates/gwe-headless/src/dedicated/server.rs#L524), [`sim/sim.rs:5274`](../crates/gwe-sim/src/sim.rs#L5274).

27 декабря 2026 года. Код фиксирован по `0524306`. Статические ссылки относятся к этой версии, если явно не указана другая. Для исполняемых файлов и библиотек ниже приведены контрольные суммы. Версия набора ресурсов отдельно не фиксировалась. Настройки и целевые пороги в планах предложены для тестов. Приёмку исправлений и готовность новых функций ещё предстоит проверить.

## Очередь для нескольких исполнителей

| План | Начинать независимо | Что должно сойтись перед общим тестом |
|---|---|---|
| [100. Выделенный сервер](100-dedicated-server-timing-load-and-recovery.md) | Подключение возврата в клиенте, отчётность, проверка уменьшения лимита и остановки | Согласованный тик и подтверждённое поколение сохранения |
| [101. Переходы между локациями](101-level-transitions-and-world-continuity.md) | Очистка связей ALife, переносимый снимок, таймер автосохранения, каталог переходов | Одна долговечная сущность, один владелец, новый контроллер и чистая установка |
| [102. Интерактивная физика](102-interactive-physics-and-ragdoll.md) | Жизнь независимо от AI, очистка суставов, лучи, измеритель и профиль двери | Одно препятствие для игрока, NPC, сервера и попадания |
| [103. Мутанты](103-mutants-packs-and-creature-animation.md) | Валидатор секций и клипов, согласование времени, форма тела, выбор цели | Действие сохраняет свои номер и фазу, контакт возможен только с исходным поколением цели |

**Общее условие.** Идентификатор сессии, номер участника сети, ключ персонажа кампании, локальная пара слота и поколения, номер физического тела и индекс отрисовки решают разные задачи. Определить перевод между ними один раз на границе владельца мира. Для устаревшей ссылки нужен проверяемый отказ. Отдельно маркировать тик мира, тик движения и время публикации.

1. В первую волну отдать одному исполнителю изменения удаления и возрождения в `gwe-sim` для 101 и 103. Второй отвечает за жизненный цикл хозяина сети 100. Третий берёт адаптер Rapier 102. Четвёртый проверяет данные и фазы атак 103. Таймер карты, сценарии перезапуска, привязка визуальных объектов и валидатор выходов могут выполняться отдельно.
2. Во второй волне объединить транзакцию сохранения и перехода 100/101 через один ответственный компонент. Интеграцию в `gwe-app/src/main.rs` проводить у одного владельца. Отдельно связать двери, навигацию и намерения 102/103, не меняя порядок шага одновременно с оптимизацией 62.
3. Приёмка на одной записи ввода. Войти на сервер, взять вещь из ящика, открыть дверь, оторваться от стаи, сохранить при замахе, перейти с отрядом на B и вернуться. В отдельных ветках потерять связь до и после подтверждения, прервать процесс при записи, выгрузить старую карту, заменить NPC в прежнем слоте. Сравнить с чистым прохождением количество вещей, владельцев, атак, наград, таймеры, состояние двери, принадлежность отряда и возраст клиентских поз. Без готового перехода проверять части раздельно.
4. Финальные замеры провести на одной зафиксированной release-версии. Зафиксировать параметры симуляции, материал уровня, начальное состояние, число потоков, фон, время прогрева и разные перцентили. Измерять пиковую память во время переключения и остаток после 100 циклов. Не складывать p95 различных программ. Новые форматы вводить с версией и проверяемой миграцией. Публичный Plugin API в этом ревью не менялся.

## Стенд и ограничения

- Windows x64, Core Ultra 9 285K, Rust 1.97.1, 4 потока Rayon. Использованы **готовый** `target/debug/gwe-headless.exe` и имеющиеся `.rlib`. Движок не собирался. Скомпилированы только внешние измерители с `rustc -C opt-level=2`. В 100 они связаны с debug-зависимостями, в 101–103 использованы release-зависимости. Производительность разных профилей напрямую не сравнивать.
- Во время ревью другие сессии продолжали работу. Точное соответствие EXE и библиотек конкретному коммиту не установлено. У активного debug-каталога успели обновиться библиотеки с прежними именами. Первая пара хешей использована для `lab100` и `resume100`, вторая — для `limit100` и `finish100`. Уменьшение ёмкости проверено также через готовый EXE. В контрольном длинном прогоне 217 из 234 отметок содержали хотя бы один фоновый процесс из ограниченного списка измерителя. Два длительных прогона частично совпадали с другими опытами. Наблюдавшиеся хвосты задержки характеризуют работу под нагрузкой на этой машине. Чистый серверный предел неизвестен.
- После основного среза сверены изменения до `101236a`. В 94B обновилась запись в `gwe-save`, в 62 — публикация мира, индекс статической геометрии, разделение движения толпы и шага Rapier, параллельный сбор данных о контактах. При реализации повторить испытания с динамическими препятствиями и обработкой ошибок именно на новой версии. Актуализация не означает повторного запуска каждой ветки.
- Ресурсы читались из `D:/Games/GlobalWarRust`. Состав ресурсов проверялся по фактически загруженным файлам. Для сервера и локального теста WorldSim скопированы только перечисленные в скрипте файлы, без полной таблицы материалов. Инвентарь профильной карты этим стендом целиком не покрыт. Для графа, привязки ALife, конфигов и скелетов используется полный набор на чтение. Игровые сейвы пользователя, ресурсы и исходный код движка не изменялись.
- Возобновление проверено в памяти локального стенда. Для клиентских сценариев используется адрес `127.0.0.1`. Сам штатный сервер открывает UDP на `0.0.0.0` с автоматически выбранным портом, объявления LAN отключены. Правила брандмауэра не менялись. Повторять в изолированной тестовой среде. Полные внутренние логи содержат технические данные сессий, для передачи использовать отфильтрованные результаты. Аварийный опыт останавливает только созданный им дочерний процесс, работающий с отдельной копией каталога.
- Не проверялись сутки службы, игровой клиент с реальным перемещением 64 игроков, сетевой переход уровней, новое поведение стаи и игровая физика тел. Серии по частям отделены от критериев будущего интеграционного теста.

## Результаты для сверки

В 100 `MEAS` — внешний измеритель. `wall` охватывает цикл и обслуживание клиентов, `resets` — переносы внешнего срока, `late` — вызовы `tick_once` дольше 16,67 мс. Пары `done` в опыте возврата — номер итерации и миллисекунды от начала загрузки. У памяти по порядку секунды, RSS и private в МиБ, дескрипторы, потоки. Для повторной серии также количество фоновых процессов, общая загрузка CPU в процентах и процессорное время. В строках окон по 1800 тиков указаны начало, число, p50, p95 и превышения.

В 101 `ROUND` — номер, создание A, запись, байты, удаление A, создание B, удаление B, создание A, загрузка, затем контрольные значения. `BIND` — связанный агент до и после замены. В 102 `BENCH` — повтор, скелеты, плотное размещение, плохие конечные положения, создание, удаление и для каждого из четырёх интервалов p50/p95/max. В 103 `AI` — агенты, переопределение дальности (0 означает штатную), повтор, p50/p95/p99, выстрелы, LOS, живые, застревания и возвраты на опору. `PICK` показывает выбранные клипы и скорости. `BENCH` — каталог, существа, матрицы, смешивание, p50/p95/p99. Все временные величины шага — мс. В финальном списке отсутствующих привязок указаны секция, таблица и ключ. В `extra` проверяются и встроенные движения.

<details>
<summary>Контрольные суммы EXE и библиотек, SHA-256</summary>

```text
gwe-headless 1ff9600116a1d4e08e688df66a7515b479d47eebeeffd7c2bc6d067361044321
lab100 a45dd4cc8ca726dcb70c845c07e572e22f0a1dabaf1ea9e645715c970ee84e80
resume100 891bdff4985b1eac271daf81dc0490df5de3af3ebe6bed8ae76737af64df3853
limit100 e78f6f49b4491c0405bc9ca11d61ffa54244e929e4d7c8e8f78011ae5e2b2fa7
finish100 28122bb808580e4b67dab34b679d6bbe047d3c9e31f7d76771283f7566d40950
world101 ae582b71275df6ca25deb9a70326df070f76b0bc3730114150445f85b3376b56
bind101 4e8cf2bc235f07300e54f0df39a596c09b62aaa66cb69ef8ea4a9cfba80b59eb
data101 f103c9dc189b39983063a151ec88539004abef75212fb3376ea31fda3333ae4c
phys102 152f1a4f9b0261f545ccdb3eb39f6efb2497668994e8a393a6ebb3760f5770b3
inter202 0455bd5801c5210fb15422c17cff4d5c9c540c6ffdba79a6a2391c850dacdcee
creature103 833fc870652fe685d784f24ef505b5ce965f43f805cdc7b459276c95e345f05b
mapping103 ada2e8b0221fe84906e89550467eef07dc090ad4c8542a4dd7a841c1660d8490
extra103 327956d7e7104f5e3df38e4295c43f46efd7adc5dc8797aee98bb56b23a72cb1
stale103 1939e29343ed05f104ac655400dc9022ba7ca47338798e40e91b3d81bfd515ed
debug 1
libgwe_headless-d5b14104c15a083e.rlib 01ea1e4cd64088ccb73d454d695f548ff8d83fd20281fd8d2a7df9f2a056f3e9
libgwe_net_session-535ff7d05fcfdee0.rlib a7d044d1dbe3f04a6f050702f1e52dcb9c182a3e947bd344bb7e5b730863bb41
debug 2
libgwe_headless-d5b14104c15a083e.rlib 484434d807038bf5c125b1ad89e139b973479d532949660c5e722cdf2a1bff85
libgwe_net_session-535ff7d05fcfdee0.rlib ae27e865b0826a84ff57dbfdaba31e4b75a4bcbaf736adec17c3244a445e2c06
release
libgwe_alife-0846a26fe28c83fb.rlib a3f297ffe19832596b5143db9e6208889543a8f79a15449e12c34df2eb0a66ea
libgwe_configs-ef38c203c8d6cf4c.rlib 50c9bcf35fba4dcf02cd636822b18945f9332f0b920b26430ebd1c1dab9280dd
libgwe_sim-26282431bdd125c4.rlib 6b88e1754817340e49bfdfc52f28aa4a3a7eb3baaac38f0533a4c4b0ef6bfaab
libgwe_physics-128c207fe78ae9e6.rlib 7ce9392032cc55b4563e16b7f96f0de5f4ea11ab1d6e1dae5d0b435fb5f29711
libgwe_physics_rapier-b2b7a3601d3840a0.rlib 482a149d58910840d4659e726be64e5a6c3ac5c89de5234b4d92b5d009f02fee
libgwe_anim-805fffde30a99d03.rlib 86934ef3f0858b61cc047d020d487c1b29364139007df2f16fd484392a6b1172
libgwe_assets_xray-87763f3d2c042b23.rlib 8e8c4b1b2b7767a1331ba9003f02230f4e643dd51ea7159c7dea3e0f2f5e600f
```

</details>

<details>
<summary>100. Тики, клиенты, нагрузка и восстановление</summary>

```text
tail
udp 2272 pkt / 609464 B (32.5 KB/s) rx=2088 pkt / 46254 B (2.5 KB/s) retransmits=0 drops=8 rtt=0.0 ms
MEAS finish n=66000 m=16 mode=fast wall=17.6347 resets=0 first=Some(60002) done=Some(60335) connected=16 players=1062 tick95=0.5564 rx=46254 tx=609464 retr=0 dropped=0 coalesced=0 snapshots=544
MEAS all n=66000 p50=0.1111 p95=0.5532 p99=3.6134 max=32.3048 late=2
MEAS before n=60000 p50=0.1101 p95=0.5567 p99=3.6021 max=32.3048 late=2 after n=6000 p50=0.1179 p95=0.4902 p99=3.7055 max=7.4282 late=0
s1
udp 289 pkt / 78893 B (16.7 KB/s) rx=226 pkt / 4985 B (1.1 KB/s) retransmits=0 drops=0 rtt=0.0 ms
MEAS finish n=240 m=1 mode=normal wall=3.9844 resets=0 first=Some(2) done=Some(2) connected=1 players=243 tick95=0.9741 rx=4985 tx=78893 retr=0 dropped=0 coalesced=0 snapshots=67
MEAS all n=240 p50=0.6087 p95=0.9746 p99=3.4361 max=6.5928 late=0
s16
udp 6864 pkt / 3160520 B (467.0 KB/s) rx=5408 pkt / 118710 B (17.5 KB/s) retransmits=0 drops=8 rtt=0.0 ms
MEAS finish n=360 m=16 mode=normal wall=5.9847 resets=0 first=Some(2) done=Some(9) connected=16 players=362 tick95=2.0395 rx=118710 tx=3160520 retr=0 dropped=0 coalesced=0 snapshots=1584
MEAS all n=360 p50=0.7193 p95=2.0397 p99=3.9915 max=10.2587 late=0
s64
udp 24041 pkt / 17834122 B (3786.0 KB/s) rx=11349 pkt / 252507 B (53.6 KB/s) retransmits=0 drops=317 rtt=0.0 ms
MEAS finish n=240 m=64 mode=normal wall=3.9919 resets=2 first=Some(2) done=Some(65) connected=64 players=243 tick95=4.3796 rx=252507 tx=17834122 retr=0 dropped=0 coalesced=0 snapshots=3393
MEAS all n=240 p50=1.0614 p95=4.3800 p99=11.3587 max=16.5170 late=0
slow
udp 6955 pkt / 3235530 B (480.5 KB/s) rx=5225 pkt / 115162 B (17.1 KB/s) retransmits=0 drops=8 rtt=0.0 ms
MEAS finish n=360 m=16 mode=slow wall=5.9845 resets=0 first=Some(2) done=Some(9) connected=16 players=362 tick95=1.8163 rx=115162 tx=3235530 retr=0 dropped=400 coalesced=0 snapshots=1568
MEAS all n=360 p50=0.7543 p95=1.8169 p99=3.6039 max=9.8924 late=0
stall
udp 4728 pkt / 2101128 B (421.9 KB/s) rx=3688 pkt / 81270 B (16.3 KB/s) retransmits=0 drops=8 rtt=0.0 ms
MEAS finish n=240 m=16 mode=stall wall=4.2558 resets=1 first=Some(2) done=Some(9) connected=16 players=244 tick95=1.7960 rx=81270 tx=2101128 retr=0 dropped=0 coalesced=0 snapshots=1088
MEAS all n=240 p50=0.7865 p95=1.7966 p99=5.7258 max=9.8030 late=0
s16x
udp 6960 pkt / 3179944 B (472.0 KB/s) rx=5400 pkt / 118758 B (17.6 KB/s) retransmits=0 drops=8 rtt=0.0 ms
MEAS finish n=360 m=16 mode=normal wall=5.9844 resets=0 first=Some(2) done=Some(9) connected=16 players=362 tick95=2.0478 rx=118758 tx=3179944 retr=0 dropped=0 coalesced=0 snapshots=1600
MEAS all n=360 p50=0.8003 p95=2.0489 p99=3.6896 max=9.9140 late=0
battle
udp 3436 pkt / 1967041 B (400.4 KB/s) rx=1856 pkt / 40568 B (8.3 KB/s) retransmits=0 drops=0 rtt=0.0 ms
MEAS finish n=240 m=8 mode=normal wall=3.9890 resets=1 first=Some(2) done=Some(2) connected=8 players=243 tick95=7.9767 rx=40568 tx=1967041 retr=0 dropped=52664 coalesced=0 snapshots=520
MEAS all n=240 p50=3.3231 p95=7.9770 p99=10.0819 max=16.0351 late=0
save8
udp 1780 pkt / 613620 B (165.9 KB/s) rx=1320 pkt / 29208 B (7.9 KB/s) retransmits=0 drops=0 rtt=0.0 ms
MEAS finish n=180 m=8 mode=save wall=2.9841 resets=0 first=Some(2) done=Some(2) connected=8 players=182 tick95=1.4587 rx=29208 tx=613620 retr=0 dropped=0 coalesced=0 snapshots=392
MEAS all n=180 p50=0.6646 p95=1.4598 p99=5.7515 max=9.3256 late=0
soak
udp 301977 pkt / 178542690 B (693.7 KB/s) rx=185882 pkt / 4124860 B (16.0 KB/s) retransmits=0 drops=8 rtt=0.0 ms
MEAS finish n=10800 m=16 mode=slow wall=250.5335 resets=1551 first=Some(2) done=Some(8) connected=16 players=13313 tick95=51.4375 rx=4124860 tx=178542690 retr=0 dropped=6732 coalesced=0 snapshots=57264
MEAS all n=10800 p50=3.1609 p95=51.4380 p99=124.6194 max=420.8215 late=1397
control
udp 174639 pkt / 103427257 B (807.7 KB/s) rx=111644 pkt / 2450390 B (19.1 KB/s) retransmits=0 drops=8 rtt=0.0 ms
MEAS finish n=7200 m=16 mode=normal wall=124.2599 resets=259 first=Some(2) done=Some(9) connected=16 players=7434 tick95=12.9331 rx=2450390 tx=103427257 retr=0 dropped=2432 coalesced=0 snapshots=32928
MEAS all n=7200 p50=2.9657 p95=12.9343 p99=30.8157 max=109.6469 late=198
soak memory [[0.0, 1.86, 0.36, 22, 4], [30.75, 59.95, 54.16, 78, 5], [61.42, 60.7, 54.57, 79, 5], [94.44, 60.71, 54.57, 78, 5], [131.66, 60.72, 54.57, 78, 5], [163.61, 60.73, 54.57, 78, 5], [194.08, 60.74, 54.57, 79, 5], [224.54, 60.86, 54.71, 79, 5]] [251.06, 60.88, 54.71, 78, 5]
soak 0 1800 3.0382 23.918 180
soak 1800 1800 1.9149 14.5154 71
soak 3600 1800 25.9487 133.5973 1138
soak 5400 1800 1.9409 6.9561 8
soak 7200 1800 1.8855 5.7608 0
soak 9000 1800 2.5188 7.9783 0
control memory [[0.0, 1.81, 0.36, 3, 4, 4, 37.3, 0.766], [34.16, 59.97, 53.95, 79, 5, 1, 12.1, 11.25], [65.69, 60.5, 54.36, 79, 5, 1, 22.8, 21.938], [97.0, 60.53, 54.37, 79, 5, 4, 21.3, 31.422]] [124.93, 60.57, 54.37, 78, 5, 4, 22.4, 44.078]
control 0 1800 3.3766 27.7552 195
control 1800 1800 2.4091 8.4464 1
control 3600 1800 2.2063 7.5234 0
control 5400 1800 3.9704 11.8384 2
resume MEAS round=0 ready=1337 done=Some((4, 1752)) resumed=0 joined=16 held=0 expired=0
resume dedicated: summary ticks=32 sim_tick=32 agents=128
resume dedicated: save session restored players=16 held=16 dropped=0 items=0 authority_peers=16 | apply=0.19 ms
resume MEAS round=1 ready=809 done=Some((8, 971)) resumed=16 joined=16 held=0 expired=0
resume dedicated: summary ticks=32 sim_tick=64 agents=128
resume dedicated: save session restored players=16 held=16 dropped=0 items=0 authority_peers=16 | apply=0.17 ms
resume MEAS round=2 ready=930 done=Some((9, 1087)) resumed=16 joined=16 held=0 expired=0
resume dedicated: summary ticks=32 sim_tick=96 agents=128
limit MEAS round=0 ready=636 done=Some((8, 806)) resumed=0 joined=16 held=0 expired=0
limit dedicated: summary ticks=32 sim_tick=32 agents=128
limit dedicated: save session restored players=16 held=16 dropped=0 items=0 authority_peers=16 | apply=0.20 ms
limit MEAS round=1 ready=751 done=None resumed=2 joined=2 held=14 expired=0
limit dedicated: summary ticks=180 sim_tick=212 agents=128
finish dedicated: summary ticks=1 sim_tick=1 agents=32
finish MEAS after_finish first=1 current=2 second=1
restore dedicated: save session restored players=8 held=0 dropped=8 items=0 authority_peers=8 | apply=0.28 ms
restore dedicated: summary ticks=120 sim_tick=300 agents=128
wrong error: dedicated: --load active: save 'active' is for level 'labx8' (the server runs 'factory')
back dedicated: save session restored players=0 held=0 dropped=0 items=0 authority_peers=0 | apply=0.02 ms
back dedicated: summary ticks=20 sim_tick=320 agents=128
after dedicated: save session restored players=0 held=0 dropped=0 items=0 authority_peers=0 | apply=0.02 ms
after dedicated: summary ticks=60 sim_tick=360 agents=128
reduced dedicated: save session restored players=16 held=16 dropped=0 items=0 authority_peers=16 | apply=0.23 ms
reduced dedicated: summary ticks=12 sim_tick=108 agents=128
```

</details>

<details>
<summary>101. Граф, спавн, повторная загрузка и разрыв связи ALife</summary>

```text
LIFE 0 before=true hp=100
LIFE 0 damage=false hp=0
ROUND 0 544.599 2.182 94347 0.979 1341.788 9.168 572.285 1.136 t=60 hp=0->0 id=true same=true err="snapshot level mismatch: snapshot is for level 'labx8', the world simulates 'factory'" ok=Ok(())
LIFE 1 before=true hp=100
LIFE 1 damage=false hp=0
ROUND 1 510.721 1.279 94347 0.956 1316.888 10.863 538.600 1.172 t=60 hp=0->0 id=true same=true err="snapshot level mismatch: snapshot is for level 'labx8', the world simulates 'factory'" ok=Ok(())
LIFE 2 before=true hp=100
LIFE 2 damage=false hp=0
ROUND 2 497.801 0.978 94347 1.019 1334.314 9.865 546.119 0.998 t=60 hp=0->0 id=true same=true err="snapshot level mismatch: snapshot is for level 'labx8', the world simulates 'factory'" ok=Ok(())
BIND factory 128 loaded=true save_before=None
BIND 0 Some((0, 1)) -> Some((0, 2)) after=Some("cannot save snapshot: ALife member 0 generation 1 does not match agent slot 0 generation 2")
BIND after_step=None
BIND fresh=Err("cannot load snapshot: invalid snapshot data: agent 0 character id mismatch: snapshot 128, world 0")
BIND labx8 128 loaded=true save_before=None
BIND 0 Some((0, 1)) -> Some((0, 2)) after=Some("cannot save snapshot: ALife member 0 generation 1 does not match agent slot 0 generation 2")
BIND after_step=None
BIND fresh=Err("cannot load snapshot: invalid snapshot data: agent 0 character id mismatch: snapshot 128, world 0")
GRAPH 35 5999 14833 1.893
LV pripyat 30 216 596 5099
LV labx8 31 41 84 5315
CROSS 128 95 2 14705
ARC pripyat l11_pripyat 1
ARC pripyat jupiter_underground 1
ARC pripyat labx8 1
ARC labx8 pripyat 1
ALL 22081 {"AI_TRD_S": 2, "AMMO": 176, "ARTEFACT": 3, "D_PDA": 1, "EQU_STLK": 16, "E_HLMET": 1, "G_F1": 27, "G_RGD5": 22, "II_ATTCH": 4, "II_EXPLO": 202, "II_FOOD": 119, "LVL_CHNG": 125, "O_BRKBL": 995, "O_CLMBL": 550, "O_DSTR_S": 3485, "O_PHYS_S": 797, "SCRIPTZN": 2, "SCRPTART": 2, "SCRPTCAR": 8, "SMRTTRRN": 569, "SMRT_C_S": 3449, "SO_HLAMP": 1310, "SPC_RS_S": 1364, "S_ACTOR": 1, "S_FOOD": 452, "S_INVBOX": 2987, "S_M209": 8, "S_OG7B": 3, "S_VOG25": 9, "WP_AK74": 32, "WP_ASHTG": 3, "WP_BINOC": 1, "WP_BM16": 2, "WP_GLAUN": 3, "WP_LR300": 3, "WP_PM": 20, "WP_RG6": 1, "WP_RPG7": 3, "WP_SCOPE": 2, "WP_SILEN": 1, "ZS_BFUZZ": 205, "ZS_GALAN": 380, "ZS_MBALD": 3112, "ZS_MINCE": 282, "ZS_NGRAV": 2, "ZS_RADIO": 930, "ZS_TORRD": 14, "Z_CFIRE": 396}
LOCAL factory 358 {"AI_GRAPH": 104, "LVL_CHNG": 2, "O_CLMBL": 24, "SMRTTRRN": 16, "SMRT_C_S": 73, "SPC_RS_S": 43, "S_INVBOX": 12, "ZS_MBALD": 45, "ZS_RADIO": 4, "Z_CFIRE": 35}
LOCAL fake_start 4 {"AI_GRAPH": 2, "LVL_CHNG": 1, "S_ACTOR": 1}
LOCAL labx8 367 {"AI_GRAPH": 41, "AMMO": 29, "D_PDA": 1, "G_F1": 3, "G_RGD5": 3, "II_FOOD": 8, "LVL_CHNG": 1, "O_CLMBL": 18, "O_DSTR_S": 128, "O_PHYS_S": 18, "SMRTTRRN": 3, "SO_HLAMP": 30, "SPC_RS_S": 8, "S_FOOD": 35, "S_INVBOX": 11, "S_VOG25": 3, "WP_AK74": 3, "WP_GLAUN": 1, "WP_PM": 5, "ZS_MBALD": 11, "ZS_RADIO": 6, "ZS_TORRD": 1}
LOC 3 records=729 unique=367 repeated=358 stories=7 repeated_names=0 changes={("all", "LVL_CHNG", "level_changer"): 125, ("factory", "LVL_CHNG", "level_changer"): 2, ("fake_start", "LVL_CHNG", "level_changer"): 1, ("labx8", "LVL_CHNG", "level_changer"): 1}
INTER 358
```

</details>

<details>
<summary>102. Все интервалы физики, шарнир, сфера и устаревшие связи</summary>

```text
STALE 100
BENCH,0,0,false,0,0.0022,0.0001,0.0005,0.0028,0.3311,0.0004,0.0005,0.0005,0.0004,0.0005,0.0005,0.0004,0.0005,0.0005
BENCH,0,1,false,0,0.0209,0.0062,0.0110,0.0516,0.5146,0.0137,0.0243,0.0649,0.0111,0.0126,0.0158,0.0218,0.0746,0.4439
BENCH,0,8,false,0,0.0663,0.0224,0.0652,0.1862,0.2841,0.1069,0.3919,0.9028,0.0273,0.0298,0.2438,0.1085,0.3569,0.4375
BENCH,0,8,true,0,0.0658,0.0207,0.0737,0.1041,0.2058,0.1079,0.3920,0.4721,0.0922,0.3361,0.7344,0.1099,0.3304,0.4000
BENCH,0,20,false,0,0.1830,0.0535,0.2390,0.6698,1.2930,0.1930,0.4064,0.6881,0.0870,0.2327,0.8867,0.2205,0.4046,0.5120
BENCH,0,20,true,0,0.2077,0.0646,0.1723,0.4871,0.5121,0.2426,0.4906,1.1250,0.1951,0.4510,0.7255,0.2516,0.4423,0.5420
BENCH,0,64,false,0,0.5972,0.1808,0.3947,1.3668,1.8986,0.5045,0.9828,1.7802,0.2497,0.4376,1.6286,0.5127,1.2506,1.5008
BENCH,0,64,true,0,0.5434,0.1931,0.4119,1.3661,1.6357,0.6985,2.1226,2.8607,0.4847,1.7137,3.1795,0.7717,2.3865,3.4431
BENCH,1,0,false,0,0.0000,0.0000,0.0004,0.0012,0.0101,0.0004,0.0004,0.0005,0.0004,0.0004,0.0005,0.0004,0.0004,0.0004
BENCH,1,1,false,0,0.0086,0.0064,0.0120,0.0321,0.0894,0.0133,0.0527,0.1374,0.0111,0.0127,0.0165,0.0159,0.0639,0.3194
BENCH,1,8,false,0,0.0787,0.0280,0.0831,0.2067,0.5841,0.1098,0.3923,1.6022,0.0281,0.0307,0.0357,0.1276,0.5142,1.2182
BENCH,1,8,true,0,0.0678,0.0331,0.1110,0.4605,0.4723,0.1222,0.4860,0.7162,0.1015,0.4912,1.9183,0.1359,0.3995,0.6137
BENCH,1,20,false,0,0.2346,0.0591,0.2030,0.8789,1.0549,0.2024,0.5252,0.6670,0.1044,0.3687,1.4008,0.2289,0.5857,0.7353
BENCH,1,20,true,0,0.3234,0.0565,0.3780,0.6270,0.6289,0.2602,0.6943,1.5184,0.2519,0.4457,0.6415,0.2628,0.5962,1.1504
BENCH,1,64,false,0,0.5096,0.2202,0.5505,1.6397,1.9430,0.5454,1.7377,2.1132,0.2681,0.6748,1.2237,0.5817,1.7874,2.5395
BENCH,1,64,true,0,0.5197,0.1852,0.4195,1.4105,1.4634,0.8682,1.9524,3.3185,0.4674,1.3922,2.2059,0.6816,1.5266,2.5683
BENCH,2,0,false,0,0.0001,0.0001,0.0004,0.0011,0.0092,0.0004,0.0004,0.0005,0.0004,0.0004,0.0005,0.0004,0.0004,0.0005
BENCH,2,1,false,0,0.0224,0.0047,0.0116,0.0471,0.0628,0.0145,0.0227,0.1744,0.0105,0.0112,0.0126,0.0173,0.0565,0.2306
BENCH,2,8,false,0,0.0941,0.0251,0.0767,0.3108,0.3185,0.1020,0.1393,0.3855,0.0276,0.0287,0.0299,0.1224,0.4437,1.1412
BENCH,2,8,true,0,0.0775,0.0234,0.0898,0.3999,0.4390,0.1339,0.5459,1.2532,0.0841,0.2553,0.3222,0.1077,0.3716,0.4108
BENCH,2,20,false,0,0.2628,0.0626,0.1654,0.2355,0.4967,0.3119,0.8344,0.9448,0.0890,0.3924,1.1348,0.2107,0.5853,1.5477
BENCH,2,20,true,0,0.2365,0.0620,0.2483,1.1735,1.7583,0.2370,0.6005,1.0038,0.1933,0.4113,0.6618,0.2833,0.4782,0.9492
BENCH,2,64,false,0,0.4719,0.2440,0.9502,1.4540,1.8054,0.6691,1.6270,2.0692,0.3231,0.6635,1.2403,0.5152,0.8063,0.9995
BENCH,2,64,true,0,0.4850,0.2032,0.4447,1.1435,1.3510,0.6798,0.9949,1.2983,0.5155,0.7456,0.9615,0.7114,0.8344,1.0367
peak 6 false -0.04500
wall 6 false 0
peak 6 true -0.04500
wall 6 true 0
peak 12 false -0.04500
wall 12 false 0
peak 12 true -0.04500
wall 12 true 0
peak 24 false -0.04397
wall 24 false 0
peak 24 true -0.04397
wall 24 true 0
peak 36 false -0.04282
wall 36 false 0
peak 36 true -0.04282
wall 36 true 0
peak 60 false -0.04052
wall 60 false 0
peak 60 true -0.04052
wall 60 true 0
peak 90 false -0.03765
wall 90 false 0
peak 90 true -0.03765
wall 90 true 0
door 1 Vec3 { x: 0.49857548, y: -1.8571555e-18, z: -0.038955443 }
door 30 Vec3 { x: 0.08498357, y: 3.410773e-17, z: -0.49272493 }
door 60 Vec3 { x: 0.08498357, y: 3.4107783e-17, z: -0.49272493 }
door 120 Vec3 { x: 0.08498357, y: 3.4107783e-17, z: -0.49272493 }
door 240 Vec3 { x: 0.08498357, y: 3.4107783e-17, z: -0.49272493 }
```

</details>

<details>
<summary>103. Сближение, скелеты и все 87 отсутствующих соответствий секции и клипа</summary>

```text
AI 200 0 0 0.6380 0.9286 1.3912 849 2465 151 0 144
AI 200 0 1 0.6495 0.9853 1.4428 849 2465 151 0 144
AI 200 0 2 0.6476 0.9689 1.2809 849 2465 151 0 144
AI 200 1.5 0 1.1154 1.4422 1.7546 644 1285 172 0 316
AI 200 1.5 1 1.1096 1.4771 1.8992 644 1285 172 0 316
AI 200 1.5 2 1.1392 1.5586 2.0713 644 1285 172 0 316
AI 1000 0 0 3.6681 4.6888 6.6442 5246 9437 696 0 363
AI 1000 0 1 3.6315 4.5630 6.6763 5246 9437 696 0 363
AI 1000 0 2 3.6314 4.8439 7.0362 5246 9437 696 0 363
AI 1000 1.5 0 6.9042 8.2007 10.2583 4092 6174 810 0 1021
AI 1000 1.5 1 6.8811 8.2066 10.0267 4092 6174 810 0 1021
AI 1000 1.5 2 6.9000 8.2184 10.2915 4092 6174 810 0 1021
TARGET observer=0 previous=Some((95, 1)) new=Some((95, 2)) immediate=Some(95)
TARGET 1 Some(95)
TARGET 2 Some(95)
TARGET 3 Some(95)
TARGET 4 Some(95)
TARGET 5 Some(95)
TARGET 6 Some(95)
PICK,borya,monsters/borya/borya.ogf,stand_run_0,1,stand_attack_0,1
PICK,burer,monsters/burer/burer.ogf,stand_run_fwd_0,1.1,stand_power_attack_0,1.1
PICK,cat,monsters/cat/cat_normal.ogf,stand_run_dmg_0,1,stand_attack_0,1
PICK,chimera,monsters/chimera/chimera.ogf,stand_run_fwd_0,1.33,jump_attack_0,1
PICK,controller,monsters/controller/controller2a.ogf,stand_run_dmg_0,1,stand_sit_down_attack_0,1
PICK,dog,monsters/dog/dog.ogf,stand_run_dmg_0,2,stand_run_attack_0,2.2
PICK,flesh,monsters/flesh/flesh.ogf,_stand_run_0,1.1,stand_attack_0,1.2
PICK,krovosos,monsters/krovosos/krovosos.ogf,fx_run_f,1,stand_attack_0,1.8
PICK,mutant_boar,monsters/mutant_boar/mutant_boar.ogf,stand_run_fwd_test,1.6,stand_attack_0,1.3
PICK,poltergeist,monsters/poltergeist/poltergeist.ogf,stand_run_fwd_0,1.3,stand_attack_1,1.5
PICK,pseudodog,monsters/pseudodog/pseudodog.ogf,stand_run_dmg_0,1.2,_stand_attack_0,1.4
PICK,psevdogigant,monsters/psevdogigant/mini_psevdogigant.ogf,stand_idle_0,1,stand_attack_2,1
PICK,rat,monsters/rat/rat_normal1.ogf,stand_run_0,1,stand_attack_1,1.5
PICK,snork,monsters/snork/snork.ogf,stand_run_damaged_0,1.2,stand_attack_0,1
PICK,tushkano,monsters/tushkano/tushkano.ogf,stand_run_attack_0,1,stand_attack_0,1.6
PICK,zombi,monsters/zombi/zombi_1.ogf,_stand_run_0,1,stand_attack_0,1.4
BENCH,dog,64,2112,false,0.0462,0.0464,0.0483
BENCH,dog,64,2112,true,0.0790,0.0832,0.0850
BENCH,dog,256,8448,false,0.0602,0.1789,0.2918
BENCH,dog,256,8448,true,0.1056,0.2393,0.3063
BENCH,dog,1024,33792,false,0.2228,0.3991,0.4981
BENCH,dog,1024,33792,true,0.3456,0.5079,0.5901
BENCH,chimera,64,3840,false,0.0776,0.0889,0.1087
BENCH,chimera,64,3840,true,0.1326,0.1466,0.1606
BENCH,chimera,256,15360,false,0.1008,0.2201,0.3183
BENCH,chimera,256,15360,true,0.1698,0.2285,0.2924
BENCH,chimera,1024,61440,false,0.3449,0.5593,0.7084
BENCH,chimera,1024,61440,true,0.5776,0.7593,0.8060
BENCH,snork,64,3712,false,0.0767,0.0787,0.0799
BENCH,snork,64,3712,true,0.1349,0.1432,0.1533
BENCH,snork,256,14848,false,0.0956,0.2568,0.2992
BENCH,snork,256,14848,true,0.1693,0.3066,0.3848
BENCH,snork,1024,59392,false,0.3594,0.4600,0.6946
BENCH,snork,1024,59392,true,0.5889,0.7414,0.8161
BENCH,psevdogigant,64,4096,false,0.0731,0.0745,0.0777
BENCH,psevdogigant,64,4096,true,0.1218,0.1326,0.1341
BENCH,psevdogigant,256,16384,false,0.0709,0.2017,0.2440
BENCH,psevdogigant,256,16384,true,0.1268,0.3221,0.3767
BENCH,psevdogigant,1024,65536,false,0.2187,0.3731,0.4868
BENCH,psevdogigant,1024,65536,true,0.4035,0.5361,0.6421
BENCH,mixed,64,3060,false,0.0600,0.0633,0.0655
BENCH,mixed,64,3060,true,0.1230,0.1890,0.2202
BENCH,mixed,256,12240,false,0.0727,0.2288,0.3000
BENCH,mixed,256,12240,true,0.1428,0.2513,0.3204
BENCH,mixed,1024,48960,false,0.2609,0.3700,0.5164
BENCH,mixed,1024,48960,true,0.5127,0.7020,0.7938
sections 319 visual 319 mapped 319 attack 316 nonempty 316 both 316
rows 1133 tested 1133 missing 87
Counter({('SM_BLOOD', 'stand_attack_2'): 28, ('SM_DOG_S', 'stand_atack_run_0'): 21, ('SM_BOARW', 'stand_attack_run_0'): 12, ('SM_FLESH', 'stand_attack_3'): 12, ('SM_GIANT', 'jump_attack_1'): 7, ('SM_GIANT', 'stand_attack_run_0'): 7})
236
Counter({('1', 'false', False): 162, ('0', 'false', False): 29, ('0', 'true', True): 22})
475
[]
complete_missing
agru_bloodsucker,bloodsucker_attack_params_strong,stand_attack_2
bar_arena_bloodsucker,bloodsucker_attack_params_strong,stand_attack_2
bloodsucker_arena,bloodsucker_attack_params_strong,stand_attack_2
bloodsucker_black_normal,bloodsucker_attack_params_normal,stand_attack_2
bloodsucker_black_strong,bloodsucker_attack_params_strong,stand_attack_2
bloodsucker_black_weak,bloodsucker_attack_params_weak,stand_attack_2
bloodsucker_green_normal,bloodsucker_attack_params_normal,stand_attack_2
bloodsucker_green_strong,bloodsucker_attack_params_strong,stand_attack_2
bloodsucker_green_weak,bloodsucker_attack_params_weak,stand_attack_2
bloodsucker_normal,bloodsucker_attack_params_normal,stand_attack_2
bloodsucker_red_normal,bloodsucker_attack_params_normal,stand_attack_2
bloodsucker_red_strong,bloodsucker_attack_params_strong,stand_attack_2
bloodsucker_red_weak,bloodsucker_attack_params_weak,stand_attack_2
bloodsucker_strong,bloodsucker_attack_params_strong,stand_attack_2
bloodsucker_weak,bloodsucker_attack_params_weak,stand_attack_2
boar_01a_hard,boar_attack_params_hard,stand_attack_run_0
boar_01a_weak,boar_attack_params_weak,stand_attack_run_0
boar_02a_hard,boar_attack_params_hard,stand_attack_run_0
boar_02a_strong,boar_attack_params_strong,stand_attack_run_0
boar_02a_weak,boar_attack_params_weak,stand_attack_run_0
boar_jup_b9,boar_attack_params_normal,stand_attack_run_0
boar_normal,boar_attack_params_normal,stand_attack_run_0
boar_strong,boar_attack_params_strong,stand_attack_run_0
dog_cute,dog_attack_params_normal,stand_atack_run_0
dog_normal,dog_attack_params_normal,stand_atack_run_0
dog_normal_brown,dog_attack_params_normal,stand_atack_run_0
dog_normal_bulterier,dog_attack_params_normal,stand_atack_run_0
dog_normal_red,dog_attack_params_normal,stand_atack_run_0
dog_normal_white,dog_attack_params_normal,stand_atack_run_0
dog_strong,dog_attack_params_normal,stand_atack_run_0
dog_strong_black,dog_attack_params_strong_black,stand_atack_run_0
dog_strong_brown,dog_attack_params_strong,stand_atack_run_0
dog_strong_bulterier,dog_attack_params_strong,stand_atack_run_0
dog_strong_red,dog_attack_params_strong,stand_atack_run_0
dog_strong_white,dog_attack_params_strong,stand_atack_run_0
dog_weak,dog_attack_params_normal,stand_atack_run_0
dog_weak_brown,dog_attack_params_weak,stand_atack_run_0
dog_weak_bulterier,dog_attack_params_weak,stand_atack_run_0
dog_weak_red,dog_attack_params_weak,stand_atack_run_0
dog_weak_white,dog_attack_params_weak,stand_atack_run_0
flesh_01a_strong,flesh_attack_params_strong,stand_attack_3
flesh_01a_weak,flesh_attack_params_weak,stand_attack_3
flesh_02a_normal,flesh_attack_params_normal,stand_attack_3
flesh_02a_strong,flesh_attack_params_strong,stand_attack_3
flesh_02a_weak,flesh_attack_params_weak,stand_attack_3
flesh_jup_b9,flesh_attack_params_normal,stand_attack_3
flesh_normal,flesh_attack_params_normal,stand_attack_3
flesh_strong,flesh_attack_params_strong,stand_attack_3
flesh_weak,flesh_attack_params_weak,stand_attack_3
gigant_normal,m_gigant_attack_params,jump_attack_1
gigant_normal,m_gigant_attack_params,stand_attack_run_0
gigant_strong,m_gigant_attack_params_strong,jump_attack_1
gigant_strong,m_gigant_attack_params_strong,stand_attack_run_0
gigant_weak,m_gigant_attack_params_weak,jump_attack_1
gigant_weak,m_gigant_attack_params_weak,stand_attack_run_0
gw_meat_wave_boar,boar_attack_params_normal,stand_attack_run_0
gw_meat_wave_dog,dog_attack_params_normal,stand_atack_run_0
gw_wave_bloodsucker,bloodsucker_attack_params_normal,stand_attack_2
gw_wave_bloodsucker_hard,bloodsucker_attack_params_normal,stand_attack_2
gw_wave_boar,boar_attack_params_normal,stand_attack_run_0
gw_wave_boar_hard,boar_attack_params_normal,stand_attack_run_0
gw_wave_dog,dog_attack_params_normal,stand_atack_run_0
gw_wave_dog_hard,dog_attack_params_normal,stand_atack_run_0
gw_wave_flesh,flesh_attack_params_normal,stand_attack_3
gw_wave_flesh_hard,flesh_attack_params_normal,stand_attack_3
gw_wave_gigant,m_gigant_attack_params,jump_attack_1
gw_wave_gigant,m_gigant_attack_params,stand_attack_run_0
gw_wave_gigant_hard,m_gigant_attack_params,jump_attack_1
gw_wave_gigant_hard,m_gigant_attack_params,stand_attack_run_0
jup_b6_bloodsucker_1,bloodsucker_attack_params_weak,stand_attack_2
jup_b6_bloodsucker_2,bloodsucker_attack_params_weak,stand_attack_2
jup_b6_bloodsucker_3,bloodsucker_attack_params_normal,stand_attack_2
m_bloodsucker_e,m_bloodsucker_attack_params,stand_attack_2
m_boar_e,m_boar_attack_params,stand_attack_run_0
m_dog_e,m_dog_attack_params,stand_atack_run_0
m_flesh_e,m_flesh_attack_params,stand_attack_3
m_gigant_e,m_gigant_attack_params,jump_attack_1
m_gigant_e,m_gigant_attack_params,stand_attack_run_0
psysucker_normal,bloodsucker_attack_params_normal,stand_attack_2
psysucker_strong,bloodsucker_attack_params_strong,stand_attack_2
psysucker_weak,bloodsucker_attack_params_weak,stand_attack_2
warlab_main_psysucker,bloodsucker_attack_params_strong,stand_attack_2
yan_tonnel_gigant,m_gigant_attack_params_strong,jump_attack_1
yan_tonnel_gigant,m_gigant_attack_params_strong,stand_attack_run_0
zat_b38_bloodsucker_1,bloodsucker_attack_params_weak,stand_attack_2
zat_b38_bloodsucker_2,bloodsucker_attack_params_strong,stand_attack_2
zat_b38_bloodsucker_corpse,bloodsucker_attack_params_weak,stand_attack_2
```

</details>

## Повторение

Сохранить блок как внешний файл Python 3 в UTF-8, запускать из корня `gwe` с включёнными `assert`. Требуются `psutil`, Git, доступный `rustc` и MSVC для небольших программ, готовые EXE и совместимые библиотеки. Пути зависимостей относятся к машине ревью. Сравнить имена и хеши перед повтором. Если файлы уже обновились, записать новые суммы и отдельно сопоставить результаты. Папка для серии создаётся во временном каталоге. Времена зависят от фона. Сценарии ниже объединены в последовательный запуск для повторения без взаимной конкуренции.

Функция `rust` только связывает внешнюю программу с готовыми библиотеками. Для 102 используется определение тестового скелета из `0524306`. Файлы `.stat.txt` содержат код процесса, время, пиковый рабочий набор, превышение тайм-аута и число фоновых процессов перед стартом. В проверке 103 вариант `mapping` покрывает внешние движения, `extra` добавляет встроенные. Если журналы сохранились, для пересчёта достаточно импортов, пути `base`, функции `read` и секции после `# ANALYZE ONLY`.

<details>
<summary>Сценарии Python и исходники внешних программ Rust</summary>

```python
import os,sys,subprocess as sp,hashlib,time,json,re,tempfile,shutil,collections,itertools,struct,statistics,math,csv,io,psutil
from pathlib import Path
src=Path('D:/Games/GlobalWarRust')
mt=Path('D:/Games/gwe-targets/mt-session-20261227/release')
deps=mt/'deps'
def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()
def savecopy(p):
 dst=base/p.name
 shutil.copyfile(p,dst)
 assert sha(p)==sha(dst)
 print(dst.name,sha(dst))
 return dst
def other():
 return [(p.pid,p.info['name']) for p in psutil.process_iter(['name']) if str(p.info['name']).lower() in {'gwe.exe','rustc.exe','cargo.exe','link.exe','cl.exe'}]
def out(key,s): (base/(key+'.txt')).write_text(s,encoding='utf-8')
def read(key):return (base/(key+'.txt')).read_text(encoding='utf-8')


base=Path(tempfile.mkdtemp(prefix='gwe100_')).resolve()
print(base)
release=mt

v=Path('C:/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe')
linker=sp.check_output([v,'-latest','-products','*','-find','VC/Tools/MSVC/*/bin/Hostx64/x64/link.exe'],encoding='utf-8').splitlines()[0]
def env94(d):
 e={k:v for k,v in os.environ.items() if not k.startswith(('GWE_','RAYON_'))}
 e.update(TEMP=str(d),TMP=str(d),GWE_ROOT=str(d),GWE_TEST_ROOT=str(d),RUST_LOG='warn,gwe=info',RAYON_NUM_THREADS='4',RUST_BACKTRACE='0')
 return e
def rust(name,src,libnames,opts=()):
 p=base/(name+'.rs')
 p.write_text(src,encoding='utf-8')
 cmd=['rustc','--edition=2021','-C','linker='+linker,'-C','opt-level=2','-L','dependency='+str(deps)]
 for lib in (Path.home()/'.cargo/registry/src').glob('*/windows_x86_64_msvc-*/lib/windows.*.lib'):cmd+=['-L','native='+str(lib.parent)]
 for lib in (mt/'build').glob('mlua-sys-*/out/lib/lua51.lib'):cmd+=['-L','native='+str(lib.parent)]
 for k in libnames.split():
  lib=max(deps.glob('lib'+k+'-*.rlib'),key=lambda p:p.stat().st_mtime) if not ('@' in k) else deps/('lib'+k.replace('@','-')+'.rlib')
  k=k.split('@')[0]
  print(lib.name,sha(lib))
  cmd+=['--extern',k+'='+str(lib)]
 r=sp.run([*cmd,*opts,p,'-o',base/(name+'.exe')],env=env94(base),capture_output=True,timeout=60)
 if r.returncode:print(r.stderr.decode('utf-8','replace')[-2400:])
 return r.returncode==0
def runexe(name,key,args=(),dir=None,sec=70):
 d=dir or base
 t=time.perf_counter()
 bg=set(other())
 with (base/(key+'.raw')).open('wb') as log:
  p=sp.Popen([base/(name+'.exe'),*map(str,args)],cwd=d,env=env94(d),stdout=log,stderr=log,creationflags=sp.CREATE_NO_WINDOW)
  proc=psutil.Process(p.pid);peak=0;limit=False
  while p.poll() is None:
   try:peak=max(peak,proc.memory_info().peak_wset)
   except psutil.Error:pass
   if time.perf_counter()-t>sec:
    p.kill();p.wait();limit=True;break
   time.sleep(.015)
 s=(base/(key+'.raw')).read_text(encoding='utf-8',errors='replace')
 out(key,s);out(key+'.stat',json.dumps([p.returncode,round(time.perf_counter()-t,3),round(peak/2**20,2),limit,len(bg)]))
 print(key,read(key+'.stat'),flush=True)
 return s

debug=Path('target/debug').resolve()
root=base/'map'
def dbg():
 global mt,deps
 mt=debug
 deps=mt/'deps'
def go(name,key='test',args=(),sec=120):
 s=runexe(name,key,args,root,sec)
 return [l for l in s.splitlines() if l.startswith(('MEAS','dedicated: summary','dedicated: save','dedicated: error','dedicated: load'))] or s[-720:]


root.mkdir(exist_ok=True)
for lv in ['labx8','factory']:
 for f in ['configs/system.ltx']+['levels/'+lv+'/level'+x for x in ('','.ai','.geom','.cform','.ltx','.game','.spawn')]:
  k=Path('gamedata')/f
  if (src/k).exists():
   (root/k).parent.mkdir(parents=True,exist_ok=True)
   shutil.copyfile(src/k,root/k)
savecopy(debug/'gwe-headless.exe')

dbg()
assert rust("lab100",r'''use gwe_headless::dedicated::*;
use gwe_net_session::net_app::NetSession;
use std::time::{Instant,Duration};
fn stats(mut t:Vec<f64>)->String{
 t.sort_by(f64::total_cmp);
 let q=|x:usize|t[(t.len()-1)*x/100];
 format!("n={} p50={:.4} p95={:.4} p99={:.4} max={:.4} late={}",t.len(),q(50),q(95),q(99),q(100),t.iter().filter(|v|**v>1000./60.).count())
}
fn main(){
 let a:Vec<String>=std::env::args().collect();
 let mut o=DedicatedOptions::default();
 let n:usize=a[1].parse().unwrap();let m:usize=a[2].parse().unwrap();
 let start:usize=a[3].parse().unwrap();let mode=&a[4];
 o.root=std::env::current_dir().unwrap().display().to_string();
 o.cli.port=Some(0);o.cli.level=Some("labx8".into());o.cli.max_clients=Some(64);o.cli.lan_beacon=Some(false);
 o.sim.combat=true;o.sim.agents=a[5].parse().unwrap();
 if mode=="save"{o.save=Some("active".into());}
 let mut s=DedicatedServer::start(&o).unwrap();
 let addr=s.connect_addr().unwrap();let id=s.session().identity().clone();
 let mut guests=vec![];let mut ticks=Vec::with_capacity(n);
 let begin=Instant::now();let mut first=None;let mut done=None;
 let mut next=begin;let mut missed=0;
 for i in 0..n{
  if i==start{
   guests=(0..m).map(|k|NetSession::client(&addr,&format!("Guest{k}"),id.clone()).unwrap()).collect();
  }
  if i==120 && mode=="stall"{std::thread::sleep(Duration::from_millis(300));}
  if mode!="fast"{std::thread::sleep(next.saturating_duration_since(Instant::now()));}
  let t=Instant::now();s.tick_once();ticks.push(t.elapsed().as_secs_f64()*1000.);
  for (j,g) in guests.iter_mut().enumerate(){if mode!="slow"||j!=0||i<120||i>=270{g.poll();}}
  let cnt=s.session().joined_count();
  if cnt>0&&first.is_none(){first=Some(i);}
  if cnt==m&&done.is_none()&&guests.iter().all(|c|c.is_connected()){done=Some(i);}
  if (i+1)%10000==0||[29,119,269,359].contains(&i){
   let tr=guests.first().and_then(|g|g.assigned_peer()).and_then(|p|s.session().host_client_traffic(p));
   println!("MEAS at={} wall={:.3} joined={} player={:?} first={:?}",i+1,begin.elapsed().as_secs_f64(),cnt,s.session().server_player_stats().map(|p|p.ticks),tr.map(|v|(v.dropped_records,v.coalesced,v.visible_entities)));
  }
  next+=Duration::from_secs_f64(1./60.);if next<Instant::now(){missed+=1;next=Instant::now();}
 }
 let wall=begin.elapsed().as_secs_f64();let connected=guests.iter().filter(|g|g.is_connected()).count();
 let z=s.finish();
 println!("MEAS finish n={} m={} mode={} wall={:.4} resets={} first={:?} done={:?} connected={} players={} tick95={:.4} rx={} tx={} retr={} dropped={} coalesced={} snapshots={}",n,m,mode,wall,missed,first,done,connected,z.player_ticks,z.tick_p95_ms,z.bytes_rx,z.bytes_tx,z.retransmits,z.replication_dropped,z.replication_coalesced,z.snapshots_sent);
 println!("MEAS all {}",stats(ticks.clone()));
 if start>0{println!("MEAS before {} after {}",stats(ticks[..start].to_vec()), stats(ticks[start..].to_vec()));}
 std::fs::write("tick.csv",ticks.iter().map(|x|format!("{x:.6}\n")).collect::<String>()).unwrap();
}''','gwe_headless@d5b14104c15a083e gwe_net_session@535ff7d05fcfdee0')

def series(key,n,m,start,mode,agents):
 res=go('lab100',key,[n,m,start,mode,agents],300)
 print([l for l in res if 'MEAS' in l][-3:])
 shutil.copyfile(root/'tick.csv',base/(key+'.csv'))
series("tail",66000,16,60000,"fast",12)
for key,n,m,mode,agents in [('s1',240,1,'normal',128),('s16',360,16,'normal',128),('s64',240,64,'normal',128),('slow',360,16,'slow',128),('stall',240,16,'stall',128),('s16x',360,16,'normal',128),('battle',240,8,'normal',1000),('save8',180,8,'save',128)]:
 series(key,n,m,0,mode,agents)

def soak():
 with (base/'soak.raw').open('wb') as f:
  p=sp.Popen([base/'lab100.exe','10800','16','0','slow','256'],env=env94(root),cwd=root,stdout=f,stderr=f,creationflags=sp.CREATE_NO_WINDOW)
  ps=psutil.Process(p.pid);t=time.monotonic();mem=[]
  while p.poll() is None:
   try:
    info=ps.memory_info()
    mem.append((round(time.monotonic()-t,2),round(info.rss/2**20,2),round(info.private/2**20,2),ps.num_handles(),ps.num_threads()))
   except psutil.Error:break
   if time.monotonic()-t>360:p.kill();break
   time.sleep(.5)
  print('rc',p.wait(),len(mem))
 out('soak.mem',json.dumps(mem))
 out('soak',(base/'soak.raw').read_text(encoding="utf-8",errors="replace"))
 shutil.copyfile(root/'tick.csv',base/'soak.csv')
 print([l for l in read('soak').splitlines() if l.startswith('MEAS')][-3:],mem[::60])
soak()

def control():
 with (base/'control.raw').open('wb') as f:
  p=sp.Popen([base/'lab100.exe','7200','16','0','normal','256'],env=env94(root),cwd=root,stdout=f,stderr=f,creationflags=sp.CREATE_NO_WINDOW)
  ps=psutil.Process(p.pid);t=time.monotonic();mem=[]
  while p.poll() is None:
   try:
    info=ps.memory_info()
    mem.append((round(time.monotonic()-t,2),round(info.rss/2**20,2),round(info.private/2**20,2),ps.num_handles(),ps.num_threads(),len(other()),psutil.cpu_percent(),round(sum(ps.cpu_times()[:2]),3)))
   except psutil.Error:break
   if time.monotonic()-t>360:p.kill();break
   time.sleep(.5)
  print('rc',p.wait(),len(mem))
 out('control.mem',json.dumps(mem))
 out('control',(base/'control.raw').read_text(encoding="utf-8",errors="replace"))
 shutil.copyfile(root/'tick.csv',base/'control.csv')
 print([l for l in read('control').splitlines() if l.startswith('MEAS')][-3:],mem[::60])
control()

def cli(key,frames=60,lv='labx8',flags=(),agents=128):
 a=['--root',root,'--dedicated','--port',0,'--no-lan-beacon','--level',lv,'--agents',agents,'--combat','--max-clients',64,'--frames',frames,*flags]
 r=go('gwe-headless',key,a)
 print(key,[l[:230] for l in r] if isinstance(r,list) else r[-400:])
 return a
saves=root/'appdata/saves'
a=cli('restore',120,flags=['--load','active','--save','checkpoint'])
cli('wrong',1,'factory',['--load','active'])
cli('back',20,flags=['--load','checkpoint','--save','next'])
slot=saves/'checkpoint.gwesave'
h=sha(slot)
a[a.index(120)]=3600
with (base/'crash.raw').open('wb') as f:
 p=sp.Popen([base/'gwe-headless.exe',*map(str,a)],cwd=root,env=env94(root),stdout=f,stderr=f,creationflags=sp.CREATE_NO_WINDOW)
 try:
  for _ in range(500):
   if b'| ready for' in (base/'crash.raw').read_bytes():break
   time.sleep(.025)
  else:raise RuntimeError('not ready')
  time.sleep(2)
  assert p.poll() is None
 finally:
  if p.poll() is None:p.kill()
  p.wait()
print('unchanged',sha(slot)==h,h)
cli('after',60,flags=['--load','checkpoint','--save','again'])

dbg()
assert rust("resume100",r'''use gwe_headless::dedicated::*;
use gwe_net_session::net_app::NetSession;
use std::time::{Instant,Duration};
fn main(){
 let mut o=DedicatedOptions::default();
 o.root=std::env::current_dir().unwrap().display().to_string();
 o.cli.port=Some(0);o.cli.level=Some("labx8".into());o.cli.max_clients=Some(16);o.cli.lan_beacon=Some(false);
 o.sim.combat=true;o.sim.agents=128;o.save=Some("token_test".into());
 let mut tokens=vec![];
 for round in 0..=2{
  let begin=Instant::now();
  let mut s=DedicatedServer::start(&o).unwrap();
  let addr=s.connect_addr().unwrap();let id=s.session().identity().clone();
  let ready=begin.elapsed().as_millis();
  let mut guests:Vec<_>=(0..16).map(|k|{
   let mut g=NetSession::client(&addr,&format!("Guest{k}"),id.clone()).unwrap();
   if round==0{g.enable_session_resume();}else{g.resume_with_token(tokens[k]);}
   g
  }).collect();
  let mut ok=None;
  for i in 0..180 {
   s.tick_once();for g in &mut guests{g.poll();}
   if ok.is_none()&&guests.iter().all(|g|g.is_connected()&&g.session_token().is_some()){ok=Some((i,begin.elapsed().as_millis()));}
   if ok.is_some()&&i>30{break}
   std::thread::sleep(Duration::from_millis(16));
  }
  let resumed=guests.iter().filter(|g|g.resumed_from_peer().is_some()).count();
  println!("MEAS round={round} ready={ready} done={ok:?} resumed={resumed} joined={} held={} expired={}",s.session().joined_count(),s.session().reconnect_stats().active_grace,s.session().reconnect_stats().expired);
  if round==0{tokens=guests.iter().map(|g|g.session_token().unwrap()).collect();}
  let z=s.finish();assert!(z.save_failure.is_none());o.load=o.save.clone();
 }
}''','gwe_headless@d5b14104c15a083e gwe_net_session@535ff7d05fcfdee0')
print([l for l in go("resume100","resume") if l.startswith(("MEAS","dedicated: save session"))])
print(go("gwe-headless","reduced",['--root',root,'--dedicated','--port',0,'--no-lan-beacon','--level','labx8','--agents',128,'--combat','--max-clients',2,'--frames',12,'--load','token_test','--save','reduced']))

dbg()
assert rust('limit100',(base/'resume100.rs').read_text(encoding='utf-8').replace('token_test','smaller').replace('0..=2','0..=1').replace('let begin=Instant::now();','if round==1{o.cli.max_clients=Some(2);} let begin=Instant::now();'),'gwe_headless@d5b14104c15a083e gwe_net_session@535ff7d05fcfdee0')
print([l for l in go('limit100','limit') if l.startswith(('MEAS','dedicated: save session'))])

dbg()
assert rust("finish100",r'''use gwe_headless::dedicated::*;
fn main(){
 let mut o=DedicatedOptions::default();
 o.root=std::env::current_dir().unwrap().display().to_string();o.sim.agents=32;
 o.cli.level=Some("labx8".into());o.cli.port=Some(0);o.cli.lan_beacon=Some(false);
 let mut s=DedicatedServer::start(&o).unwrap();s.tick_once();
 let a=s.finish();s.tick_once();let b=s.finish();
 println!("MEAS after_finish first={} current={} second={}",a.ticks,s.ticks(),b.ticks);
}''','gwe_headless@d5b14104c15a083e')
print([l for l in go('finish100','finish') if l.startswith('MEAS')])

mt=release
deps=mt/'deps'

assert rust("data101",r'''use std::{time::Instant,path::Path,fs,collections::{BTreeMap as Map,BTreeSet as Set}};
use gwe_alife::{SpawnFile,GameGraph};
use gwe_configs::ConfigDb;
fn main(){
 let arg=std::env::args().nth(1).unwrap();let root=Path::new(&arg);let gd=root.join("gamedata");
 let p=gd.join("spawns/all.spawn");
 let t=Instant::now();let (g,_)=GameGraph::load_from_spawn_file(&p).unwrap();
 println!("GRAPH {} {} {} {:.3}",g.levels().len(),g.vertex_count(),g.edge_count(),t.elapsed().as_secs_f64()*1000.);
 let mut cross=Map::new();let mut directed=0;let mut v=vec![]; let mut e=0;
 for (i,node) in g.vertices().iter().enumerate(){for edge in g.neighbors(i as u32){
 let a=node.level_id;let b=g.vertex(edge.to).unwrap().level_id;
 if a!=b{
 *cross.entry((a,b)).or_insert(0)+=1;
 if !g.neighbors(edge.to).iter().any(|r|r.to==i as u32){directed+=1;}
 v.push((i as u32,edge.to));
 }
 }}
 for l in g.levels(){
 if let Some((sg,ids))=g.level_subgraph(l.id){
  e+=sg.edge_count();println!("LV {} {} {} {} {}",l.name,l.id,ids.len(),sg.edge_count(),ids[0]);
 }}
 println!("CROSS {} {} {} {}",v.len(),cross.len(),directed,e);
 for ((a,b),c) in cross{let x=&g.level(a).unwrap().name;let y=&g.level(b).unwrap().name;println!("ARC {x} {y} {c}");}
 let db=ConfigDb::load(root);
 let mut classes=Map::new();
 for s in db.spawn_sections(){if let Some(cl)=&s.class{*classes.entry(cl.clone()).or_insert(0)+=1;}}
 println!("DEFS {:?}",classes);
 let mut files=vec![("all".to_owned(),p)];
 for d in fs::read_dir(gd.join("levels")).unwrap().flatten(){let p=d.path().join("level.spawn");if p.is_file(){files.push((d.file_name().to_string_lossy().to_string(),p));}}
 files.sort();let mut loc=Map::new();let mut stories=Map::new();let mut changes=Map::new();
 for (name,file) in files{let bytes=fs::read(&file).unwrap();let f=if name=="all"{SpawnFile::parse_all_spawn(&bytes)}else{SpawnFile::parse_level_spawn(&bytes)}.unwrap();
 let mut cls=Map::new();let mut ids=Set::new();
 for o in &f.objects{let c=db.class_of(&o.section).unwrap_or("?");
 *cls.entry(c).or_insert(0)+=1;ids.insert(o.spawn_id);
 if let Some(story)=&o.story_name{if name!="all"{*stories.entry(story.clone()).or_insert(0)+=1}}
 if o.section.contains("level_chang")||c.contains("LVL") {*changes.entry((name.clone(),c.to_string(),o.section.clone())).or_insert(0)+=1;}
 }
 if name=="all"{println!("ALL {} {:?}",ids.len(),cls);}else{println!("LOCAL {name} {} {:?}",ids.len(),cls);loc.insert(name,ids);}
 }
 let mut count=Map::new();for ids in loc.values(){for id in ids{*count.entry(*id).or_insert(0)+=1;}}
 println!("LOC {} records={} unique={} repeated={} stories={} repeated_names={} changes={:?}",loc.len(),count.values().sum::<usize>(),count.len(),count.values().filter(|x|**x>1).count(),stories.len(),stories.values().filter(|x|**x>1).count(),changes);
 if let (Some(a),Some(b))=(loc.get("factory"),loc.get("labx8")){println!("INTER {}",a.intersection(b).count());}
}''','gwe_alife@0846a26fe28c83fb gwe_configs@ef38c203c8d6cf4c')
s=runexe('data101','data101',[src])
print(*[l[:630] for l in s.splitlines() if l.startswith(('CROSS','GRAPH','INTER','LOC ','LV labx8','LV factory','ARC factory','ARC labx8','ALL','thread'))],sep='\n')

assert rust("world101",r'''use gwe_sim::sim::{WorldSim,SimConfig};
use std::time::Instant;
fn ms(t:Instant)->f64{t.elapsed().as_secs_f64()*1000.}
fn main(){
 let root=std::env::current_dir().unwrap().display().to_string();
 let mut cfg=SimConfig{root,level:"labx8".into(),agents:128,hz:60,combat:false,plan_budget_us:0,nav_budget_us:0,..Default::default()};
 let mut retained=vec![];
 for i in 0..3{
  let t=Instant::now();let mut a=WorldSim::new(&cfg).unwrap();let at=ms(t);
  println!("LIFE {i} before={} hp={}",a.agent_alive(0),a.agent_hp(0));
  for _ in 0..5{a.apply_net_damage(0,20.).unwrap();}
  println!("LIFE {i} damage={} hp={}",a.agent_alive(0),a.agent_hp(0));
  for _ in 0..60{a.tick();}
  let id=a.agent_identity(0);let hp=a.agent_hp(0);
  let t=Instant::now();let bytes=a.save_snapshot().unwrap();let save=ms(t);
  let t=Instant::now();drop(a);let da=ms(t);
  let t=Instant::now();let mut b=WorldSim::new(&SimConfig{level:"factory".into(),..cfg.clone()}).unwrap();let bt=ms(t);
  let prev=b.save_snapshot().unwrap();let err=b.load_snapshot(&bytes).unwrap_err();let same=prev==b.save_snapshot().unwrap();
  for _ in 0..60{b.tick();}
  let t=Instant::now();drop(b);let db=ms(t);
  let t=Instant::now();let mut c=WorldSim::new(&cfg).unwrap();let ct=ms(t);
  let t=Instant::now();let ok=c.load_snapshot(&bytes);let restore=ms(t);
  println!("ROUND {i} {at:.3} {save:.3} {} {da:.3} {bt:.3} {db:.3} {ct:.3} {restore:.3} t={} hp={hp}->{} id={} same={same} err={err:?} ok={ok:?}",bytes.len(),c.tick,c.agent_hp(0),id==c.agent_identity(0));retained.push(bytes.len());
 }
 cfg.combat=true;
 for n in [200,1000]{for range in [0.,1.5]{for rep in 0..3{
  cfg.agents=n;cfg.combat_range=range;
  let mut w=WorldSim::new(&cfg).unwrap();
  let mut times=vec![];
  for i in 0..600{let t=Instant::now();w.tick();if i>=60{times.push(ms(t));}}
  times.sort_by(f64::total_cmp);
  println!("AI {n} {range} {rep} {:.4} {:.4} {:.4} {} {} {} {} {}",times[269],times[512],times[534],w.counters.shots,w.counters.combat_los,w.combat_summary().alive,w.counters.stuck,w.counters.resnapped);
 }}}
}''','gwe_sim@26282431bdd125c4')
print(runexe("world101","world101",dir=root,sec=150)[-1640:])

assert rust("bind101",r'''use gwe_sim::sim::{SimConfig,WorldSim};
fn main(){
 for level in ["factory","labx8"]{
 let cfg=SimConfig{root:std::env::args().nth(1).unwrap(),level:level.into(),agents:128,hz:60,combat:true,alife:true,alife_squads:100,alife_rate:60,plan_budget_us:0,nav_budget_us:0,..Default::default()};
 let mut w=WorldSim::new(&cfg).unwrap();
 for _ in 0..61{w.tick();}
 let ids:Vec<_>=(0..128).filter(|i|w.agent_squad(*i).is_some()&&w.agent_alive(*i)).collect();
 println!("BIND {level} {} loaded={} save_before={:?}",ids.len(),w.alife().is_some(),w.save_snapshot().err());
 if let Some(&j)=ids.first(){
  let old=w.agent_identity(j);assert!(w.remove_agent(j));assert!(w.respawn_agent(j,None));
  println!("BIND {j} {:?} -> {:?} after={:?}",old,w.agent_identity(j),w.save_snapshot().err());
  for _ in 0..60{w.tick();}
  let bytes=w.save_snapshot();
  println!("BIND after_step={:?}",bytes.as_ref().err());
  if let Ok(b)=bytes{let mut fresh=WorldSim::new(&cfg).unwrap();println!("BIND fresh={:?}",fresh.load_snapshot(&b));}
 }
 }
}''','gwe_sim@26282431bdd125c4')
print(runexe('bind101','bind',[src],sec=100)[-1050:])

code=sp.check_output(['git','show','0524306:crates/gwe-physics-rapier/src/bin/phys_bench.rs']).decode().splitlines()
a='\n'.join(code[9:17]+code[78:189])+chr(10)
assert rust("phys102",a+r'''fn bench(n:usize, pile:bool, rep:usize) {
 let mut world=RapierPhysicsWorld::with_gravity(Vec3::new(0.,-9.81,0.));
 world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(50.,0.5,50.)).at(Vec3::new(0.,-0.5,0.))).unwrap();
 let mut bodies=vec![];
 let t=Instant::now();
 for i in 0..n{
  let d=if pile {0.72}else{3.};
  let pos=Vec3::new((i%8) as f32*d,2.0+(i%3) as f32*0.1,(i/8) as f32*d);
  let group=spawn_ragdoll(&mut world,pos);
  world.apply_impulse(group[1],Vec3::new(0.01,0.,0.03)).unwrap();
  bodies.extend(group);
 }
 let add=t.elapsed().as_secs_f64()*1000.;assert_eq!(world.joint_count(),n*6);
 let mut samples=vec![];
 for i in 0..480{
  if i==420{for id in bodies.iter().step_by(7){world.apply_impulse(*id,Vec3::new(0.,0.12,0.)).unwrap();}}
  let t=Instant::now();world.step(DT);samples.push(t.elapsed().as_secs_f64()*1000.);
 }
 let mut bad=0;
 for b in &bodies {let p=world.body_transform(*b).unwrap().position;if !p.is_finite()||p.y< -0.5||p.x.abs()>50.||p.z.abs()>50.{bad+=1}}
 let t=Instant::now();for b in bodies{world.remove_body(b).unwrap();}
 let rem=t.elapsed().as_secs_f64()*1000.;
 assert_eq!(world.joint_count(),0);
 let mut p=vec![];
 for (i,j) in [(0,30),(30,120),(300,420),(420,480)]{
  let mut v=samples[i..j].to_vec();v.sort_by(f64::total_cmp);
  for x in [50,95,100]{p.push(format!("{:.4}",v[(v.len()*x+99)/100-1]))}
 }
 println!("BENCH,{rep},{n},{pile},{bad},{add:.4},{rem:.4},{}",p.join(","));
}
fn main(){
 let mut w=RapierPhysicsWorld::new();
 let mut stale=vec![];
 for _ in 0..100{
  let a=w.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.2))).unwrap();
  let b=w.add_body(&BodyDesc::dynamic(ColliderShape::sphere(0.2)).at(Vec3::Y)).unwrap();
  let j=w.add_joint(&JointDesc{body1:a,body2:b,kind:JointKind::Spherical{anchor1:Vec3::Y,anchor2:Vec3::ZERO}}).unwrap();
  w.remove_body(a).unwrap();w.remove_body(b).unwrap();assert_eq!(w.joint_count(),0);
  stale.push(j);
 }
 println!("STALE {}",stale.into_iter().filter(|j|w.remove_joint(*j).is_ok()).count());
 for rep in 0..3{for n in [0,1,8,20,64]{for pile in [false,true]{if n>1||!pile{bench(n,pile,rep)}}}}
}''','gwe_physics@128c207fe78ae9e6 gwe_physics_rapier@b2b7a3601d3840a0')
print(runexe("phys102","phys",sec=200)[:470])

assert rust("inter202",r'''use gwe_physics::{BodyDesc,ColliderShape,PhysicsWorld,Vec3 as V,Velocity};
use gwe_physics_rapier::{JointDesc,JointKind,RapierPhysicsWorld};
fn main(){
 for speed in [6.,12.,24.,36.,60.,90.] {for ccd in [false,true]{
 let mut passed=0;
 for j in 0..60{
  let mut w=RapierPhysicsWorld::with_gravity(V::ZERO);
  w.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.01,2.,2.))).unwrap();
  let mut desc=BodyDesc::dynamic(ColliderShape::sphere(0.04)).at(V::new(-1.0-speed*j as f32/3600.,0.,0.));
  if ccd{desc=desc.with_ccd();}
  let id=w.add_body(&desc).unwrap();
  w.set_body_velocity(id,Velocity{linear:V::X*speed,angular:V::ZERO}).unwrap();
  let mut max=f32::MIN; for _ in 0..24{w.step(1./60.);max=max.max(w.body_transform(id).unwrap().position.x);}if j==11{println!("peak {speed} {ccd} {max:.5}");}
  if max>0.05{passed+=1}
 }
 println!("wall {speed} {ccd} {passed}");
 }}
 let mut w=RapierPhysicsWorld::with_gravity(V::ZERO);
 let a=w.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.05,1.,0.05)).at(-V::X*0.1)).unwrap();
 let b=w.add_body(&BodyDesc::dynamic(ColliderShape::cuboid(0.5,1.0,0.04)).at(V::X*0.5)).unwrap();
 let _=w.add_joint(&JointDesc{body1:a,body2:b,kind:JointKind::Revolute{axis:V::Y,anchor1:V::X*0.1,anchor2:-V::X*0.5,limits:Some([0.,1.4])}}).unwrap();
 w.apply_impulse(b,-V::Z*0.5).unwrap();
 for i in 1..=240{w.step(1./60.);if [1,30,60,120,240].contains(&i){let t=w.body_transform(b).unwrap();println!("door {i} {:?}",t.position);}}
}''','gwe_physics@128c207fe78ae9e6 gwe_physics_rapier@b2b7a3601d3840a0')
print(runexe('inter202','inter2'))

d=src/'gamedata/meshes'
(base/'ogf.lst').write_text('\n'.join(sorted(p.relative_to(d).as_posix() for p in (d/'monsters').rglob("*.ogf"))),encoding='utf-8')
assert rust('creature103',r'''use std::{path::Path,fs,time::Instant,collections::BTreeSet};
use gwe_anim::{sample_skinning_batch, ActorAnim, AnimationClip, Skeleton};
use gwe_assets_xray::{ogf::OgfFile,omf::OmfFile};
fn main(){
 let arg=std::env::args().nth(1).unwrap();let meshes=Path::new(&arg).join("gamedata/meshes");
 let mut src=vec![];let mut selected=BTreeSet::new();
 let list=fs::read_to_string("ogf.lst").unwrap();
 for path in list.lines(){
  let model=OgfFile::parse(&fs::read(meshes.join(path)).unwrap()).unwrap();
  let bones=model.bones.len();let ik=model.ikdata.len();let refs=model.motion_refs.clone();
  let family=path.split('/').nth(1).unwrap();
  let Ok(original)=Skeleton::from_ogf(&model) else {println!("SKIP {path} {bones} {ik} {refs:?}");continue};
  let mut found=false;
  for rf in &refs{
   let mut r=rf.trim().replace(char::from(92),"/").to_lowercase();
   if !r.ends_with(".omf"){r.push_str(".omf")}
   let Ok(bytes)=fs::read(meshes.join(&r))else{continue};
   let Ok(omf)=OmfFile::parse(&bytes)else{continue};
   let mut sk=original.clone();
   if let Some(sp)=&omf.smparams{sk.apply_smparams(sp);}
   let Ok(mut clips)=AnimationClip::from_omf(&omf,&sk)else{continue};
   clips.retain(|c|!c.name.starts_with('$')&&c.track_count()>0);
   if clips.len()<2{continue}
   let mut speed=0;let mut events=0;let mut attacks=0;let mut attack_marks=0;let mut slow=0;
   for c in &clips{
    if (c.speed-1.).abs()>0.0001{speed+=1};
    if !c.events.is_empty(){events+=1};
    if c.name.contains("attack")||c.name.contains("bite"){
     attacks+=1;if !c.events.is_empty(){attack_marks+=1}if c.speed<0.9999{slow+=1}
    }
   }
   println!("FILE,{family},{path},{bones},{ik},{r},{},{speed},{events},{attacks},{attack_marks},{slow}",clips.len());
   let pick=clips.iter().position(|c|c.name.contains("run")).unwrap_or(0);
   let other=clips.iter().position(|c|c.name.contains("attack")).unwrap_or(1);
   if selected.insert(family.to_string()){
    println!("PICK,{family},{path},{},{},{},{}",clips[pick].name,clips[pick].speed,clips[other].name,clips[other].speed);
    src.push((family.to_string(),sk,clips[pick].clone(),clips[other].clone()));
   }
   found=true;break
  }
  if !found{println!("MISS {path} {bones} {ik} {refs:?}");}
 }
 for kind in ["dog","chimera","snork","psevdogigant","mixed"]{
  let set:Vec<_>=src.iter().filter(|x|kind=="mixed"||x.0==kind).collect();
  if set.is_empty(){continue}
  for n in [64,256,1024]{
   let mut out:Vec<Vec<_>>=(0..n).map(|i|vec![Default::default();set[i%set.len()].1.bone_count()]).collect();
   let total:usize=out.iter().map(|x|x.len()).sum();
   for fade in [false,true]{
    let mut actors=Vec::with_capacity(n);let mut ts=vec![];
    for t in 0..150{
     let start=Instant::now();actors.clear();
     for i in 0..n{
      let (_,sk,clip,b)=set[i%set.len()];let time=t as f32/60.+i as f32*0.037;
      actors.push(ActorAnim{skeleton:sk,clip,time,fade_clip:fade.then_some(b),fade_time:time,fade:0.43});
     }
     sample_skinning_batch(&actors,&mut out);
     if t>=30{ts.push(start.elapsed().as_secs_f64()*1000.)}
    }
    assert!(out.iter().flatten().all(|m|m.is_finite()));
    ts.sort_by(f64::total_cmp);
    println!("BENCH,{kind},{n},{total},{fade},{:.4},{:.4},{:.4}",ts[59],ts[113],ts[118]);
   }
  }
 }
}''','gwe_anim gwe_assets_xray@87763f3d2c042b23')
s=runexe('creature103','creature',[src],sec=150)
print(s[:440],s[-280:])

code=(base/'creature103.rs').read_text(encoding="utf-8").split(' for kind in [')[0]
code=code.replace('let mut src=vec![];', 'let mut src=vec![];let mut maps=std::collections::BTreeMap::new();').replace('found=true;', 'maps.insert(path.to_ascii_lowercase(),clips.iter().map(|x|(x.name.to_ascii_lowercase(),(x.speed,x.duration))).collect::<std::collections::BTreeMap<_,_>>());found=true;')
code+=r'''
 let db=gwe_configs::ConfigDb::load(Path::new(&arg));
 for s in db.spawn_sections(){
  let cls=s.class.as_deref().unwrap_or("");
  if !cls.starts_with("SM_"){continue}
  let sec=&s.section;
  let mut v=db.value(sec,"visual").unwrap_or("").trim().to_lowercase().replace(char::from(92),"/");
  if !v.is_empty()&&!v.ends_with(".ogf"){v.push_str(".ogf");}
  let att=db.value(sec,"attack_params").unwrap_or("").trim().to_lowercase();
  let set=db.resolved_items(&att);let clips=maps.get(&v);
  println!("SEC|{sec}|{cls}|{v}|{att}|{}|{}",clips.is_some(),set.len());
  for (k,v) in set{let p=clips.and_then(|m|m.get(&k.to_lowercase()));println!("MATCH|{sec}|{att}|{k}|{}|{:?}",v.split(',').next().unwrap().trim(),p);}
 }
}'''
assert rust('mapping103',code,'gwe_anim gwe_assets_xray@87763f3d2c042b23 gwe_configs@ef38c203c8d6cf4c')
s=runexe('mapping103','mapping',[src],sec=60)

code=(base/'mapping103.rs').read_text(encoding="utf-8")
code=code.replace('let mut found=false;', '''let mut found=false;
  let embedded=AnimationClip::from_ogf_motions(&model,&original).unwrap_or_default();
  println!("META|{path}|{}|{}|{}",refs.len(),embedded.len(),model.motions.is_some());
  if !embedded.is_empty(){
   maps.insert(path.to_ascii_lowercase(),embedded.iter().map(|x|(x.name.to_ascii_lowercase(),(x.speed,x.duration))).collect::<std::collections::BTreeMap<_,_>>());
  }''').replace('maps.insert(path.to_ascii_lowercase(),clips.iter().map(|x|(x.name.to_ascii_lowercase(),(x.speed,x.duration))).collect::<std::collections::BTreeMap<_,_>>());found=true;break','maps.entry(path.to_ascii_lowercase()).or_default().extend(clips.iter().map(|x|(x.name.to_ascii_lowercase(),(x.speed,x.duration))));found=true;')
assert rust('extra103',code,'gwe_anim gwe_assets_xray@87763f3d2c042b23 gwe_configs@ef38c203c8d6cf4c')
s=runexe('extra103','extra',[src],sec=60)

assert rust("stale103",r'''use gwe_sim::sim::{SimConfig,WorldSim};
fn main(){
 let cfg=SimConfig{root:std::env::current_dir().unwrap().display().to_string(),level:"labx8".into(),agents:128,hz:60,combat:true,plan_budget_us:0,nav_budget_us:0,..Default::default()};
 let mut w=WorldSim::new(&cfg).unwrap();
 for _ in 0..15{w.tick();}
 let (a,b)=(0..128).find_map(|i|w.agent_combat_target(i).map(|t|(i,t))).unwrap();
 let old=w.agent_identity(b);assert!(w.remove_agent(b));assert!(w.respawn_agent(b,None));
 println!("TARGET observer={a} previous={old:?} new={:?} immediate={:?}",w.agent_identity(b),w.agent_combat_target(a));
 for i in 1..=6{w.tick();println!("TARGET {i} {:?}",w.agent_combat_target(a));}
}''','gwe_sim@26282431bdd125c4')
print(runexe('stale103','stale',dir=root))

# ANALYZE ONLY

def report100():
 for tag in ('tail','s1','s16','s64','slow','stall','s16x','battle','save8','soak','control'):
  s=read(tag).splitlines()
  print(tag)
  for l in s:
   if l.startswith(('MEAS finish','MEAS before','MEAS all')):print(l)
   if l.startswith('dedicated: summary'):print('udp',l.split('udp tx=')[1].split(' |')[0])
 for tag in ('soak','control'):
  print(tag,'memory',json.loads(read(tag+'.mem'))[::60],json.loads(read(tag+'.mem'))[-1])
  ticks=list(map(float,(base/(tag+'.csv')).read_text().splitlines()))
  for j in range(0,len(ticks),1800):
   w=sorted(ticks[j:j+1800])
   print(tag,j,len(w),round(w[len(w)//2],4),round(w[int(len(w)*.95)],4),sum(x>1000/60 for x in w))
 for tag in ('resume','limit','finish','restore','wrong','back','after','reduced'):
  for l in read(tag).splitlines():
   if l.startswith(('MEAS','dedicated: save session','dedicated: summary','error: dedicated: --load')):
    print(tag,l.split(' elapsed')[0])
def report101():
 for tag in ('world101','bind','data101'):
  for l in read(tag).splitlines():
   if l.startswith(('GRAPH ','INTER ','LOC ','CROSS ','LIFE ','ROUND ','BIND ','LV labx8','LV pripyat','ARC labx8','ARC pripyat','LOCAL','ALL ')):print(l)
def report102():
 print(read('phys').strip())
 print(read('inter2').strip())
def report103():
 for tag in ('world101','stale','creature'):
  for l in read(tag).splitlines():
   if l.startswith(('AI ','TARGET ','PICK,','BENCH,')):print(l)
print('OUTPUT100')
report100()
print('OUTPUT101')
report101()
print('OUTPUT102')
report102()
print('OUTPUT103')
report103()
s=read('extra')
secs={z[1]:z for z in [l.split('|') for l in s.splitlines() if l.startswith('SEC|')]}
matches=[l.split('|') for l in s.splitlines() if l.startswith('MATCH|')]
print('sections',len(secs),'visual',sum(bool(v[3]) for v in secs.values()),'mapped',sum(v[5]=='true' for v in secs.values()),'attack',sum(bool(v[4]) for v in secs.values()),'nonempty',sum(int(v[6])>0 for v in secs.values()),'both',sum(v[5]=='true' and int(v[6])>0 for v in secs.values()))
r=[l for l in matches if secs[l[1]][5]=='true']
print('rows',len(matches),'tested',len(r),'missing',sum(z[5]=='None' for z in r))
print(collections.Counter((secs[l[1]][2],l[3]) for l in r if l[5]=='None'))
print(sum(int(x[6])>0 and x[5]=='true' and all(l[5]!='None' for l in r if l[1]==x[1]) for x in secs.values()))
print(collections.Counter((l.split('|')[2],l.split('|')[4],int(l.split('|')[3])>0) for l in s.splitlines() if l.startswith('META')))
print(sum(1 for l in r if l[5]!='None' and float(l[5][6:].split(',')[0])!=1.0))
print(sorted(set(l[3] for l in secs.values() if l[5]!='true')))
print('complete_missing')
for row in r:
 if row[5]=='None':print(*row[1:4],sep=',')


def summary():
 m=statistics.median
 lines=read('phys').splitlines()[1:];rows=[r.split(',') for r in lines]
 print('phys n pile bad add rem first95 hit95 late95 wake95')
 for key,rs in itertools.groupby(sorted(rows,key=lambda r:(int(r[2]),r[3])),lambda r:(r[2],r[3])):
  rs=list(rs);print(*key,*[round(m(float(r[i]) for r in rs),4) for i in [4,5,6,8,11,14,17]])
 rows=[r.split(',') for r in read('creature').splitlines() if r.startswith('FILE')]
 d={r[5]:r for r in rows}
 for label,rs in [('pairs',rows),('omf',d.values())]:
  print(label,len(rs),min(int(r[3]) for r in rs),max(int(r[3]) for r in rs),sum(r[3]!=r[4] for r in rs),*[sum(int(r[i]) for r in rs) for i in range(6,12)])
 print('miss_empty',sum(l.startswith('MISS') and l.endswith('[]') for l in read('creature').splitlines()))
 print('SM',sum(v for k,v in json.loads(next(l[5:] for l in read("data101").splitlines() if l.startswith("DEFS "))).items() if k.startswith('SM_')))
 print('life',*[l for l in read("world101").splitlines() if l.startswith(('ROUND','LIFE'))],sep='\n')
 print('animation',*[l for l in read('creature').splitlines() if l.startswith('BENCH') and (',256,' in l or ',mixed,' in l)],sep='\n')
summary()
```

</details>
