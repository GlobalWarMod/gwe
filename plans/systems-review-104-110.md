# Игровые системы GWE. Программа проверки и порядок работ 104–110

> **Статус на 28.12.2026 — Частично реализовано** · [Сводка](README.md#status) · `becdfb2`
>
> В 94A/D2 реализована часть проверки лимитов из 109B. В 93B доступно сравнение тиков для общей приёмки. Остальные целевые подсистемы в первой волне пока не внедрены.
>
> **Осталось**
>
> Закрыть 104A–110A, связать календарь, ранения, поведение NPC, КПК и UI. Сверить общий сценарий на 1/4/8 потоках при 30/60/144 FPS.
>
> Проверено по [`render/renderer.rs:8083`](../crates/gwe-render/src/renderer.rs#L8083), [`contract-tests/journal.rs:341`](../crates/gwe-contract-tests/src/journal.rs#L341).

27.12.2026. Срез кода `2fe4ed5`. Проверено 13 внешних программ. По мере работы в репозитории появились изменения до `ff196f7`, в том числе библиотека сопоставления состояния 93B, изменения обработки контактов толпы и отложенные записи GPU 88C. Тесты после исправлений выполнять на одном зафиксированном комплекте. Предложения ниже дополняют очередь работ, принятую в [указателе](README.md).

| План | Первый независимый результат |
|---|---|
| [104. Состояние персонажа, травмы, лечение и выносливость](104-actor-condition-trauma-and-treatment.md) | Исправить восстановление актёра и диапазоны значений. Измерить чтение шкал |
| [105. КПК, карта, контакты и прогресс](105-pda-map-contacts-and-progression.md) | Исправить границы графа и устаревшие маршруты, валидировать карты |
| [106. Мирное поведение NPC](106-civilian-npc-routines-and-patrols.md) | Разделить игровой и тестовый профили, исправить восстановление Logic |
| [107. Тактический AI](107-npc-tactics-cover-and-squad-coordination.md) | Разделить панику, перемещение и занятие защищённой позиции |
| [108. Время мира, сон и ускорение](108-world-clock-sleep-and-fast-forward.md) | Определить единую шкалу кампании и эталон обработки прошедшего времени |
| [109. Ручные параметры графики, подбор профиля и адаптация](109-graphics-settings-and-adaptive-quality.md) | Сверять временные профили с фактическим результатом без записи в настройки игрока |
| [110. Локализация, шрифты, фокус, Unicode и доступность](110-localization-fonts-input-and-accessibility.md) | Ограничить клавиатурный ввод верхним окном, проверить каталог и лимиты текста |

P0 — блокирует надёжную работу обозначенного сценария. P1 — исправить до массового подключения. P2 — последующие улучшения с экспериментом. Воспроизведение на стенде, вывод из исходников и предлагаемая игровая политика имеют разную силу. Показатели времени в планах относятся к проверенным операциям. Предложенные пороги и порядок внедрения требуют отдельной приёмки.

## Порядок работ

1. **Первая волна.** Параллельно взять 104A, 105A, 106A, 107A, 108A, 109A и 110A. Прежде разделить владение общими файлами. Один интегратор сериализации WorldSim для 104/106/108. Отдельно можно писать тесты установки в чистый и прогретый мир. Один владелец назначений NPC для 106/107. Независимы библиотека графа, профили рендера, проверка модальности и сборка каталога переводов.
2. **Вторая волна.** Связать календарь с травмами и деятельностью. Подготовить точки маршрута, места лагеря и укрытия. Согласовать бронирование места и отмену при смене поколения. Для карты использовать те же идентичности и знания, которые уже согласованы с 78/101. Настройки и UI подготовить отдельно, объединить переключение языка, разрешения и DPI на границе кадра.
3. **Третья волна.** Включать новые механики по отдельности. Игрок встречает отряд на стоянке, получает задание и маркер, переживает бой, лечит рану, сохраняется, возвращается, отдыхает и проверяет положение отряда. Повторить со сменой карты, перезапуском dedicated и потерей связи. До готовности интеграции проверять части раздельно.
4. **Сравнение.** На одной записи команд проверить физические тики, начало и окончание действий, здоровье, остаток курса, занятость точек, смены целей, прогресс и время событий. Отдельно поменять язык, окно, масштаб и профиль качества. Изменения представления не должны создавать игровых команд. Для многопоточного сравнения использовать 93B, если нужных полей нет — расширить внутренний снимок теста. Проверить 1/4/8 рабочих потоков и 30/60/144 FPS вывода. Протоколы GPU выполнять по очереди на одном устройстве.
5. **Итоговая проверка.** Пересмотреть взаимодействие подсистем после исправлений в 112, нагрузку и длинные игровые сессии в 113, готовность игровых возможностей в 114. Транспорт 111 остаётся отдельной отложенной темой по 46. Эти четыре проверки не входят в данный срез.

При изменениях нужно версионировать долговечные данные и описать миграцию старого слота, в том числе отсутствие необязательной секции. Обновлять сетевой формат и публичные интерфейсы отдельным согласованным изменением. В ревью менялись только планы GWE.

## Условия и ограничения

- Windows x64, Core Ultra 9 285K, Rust 1.97.1, 4 потока Rayon. Использованы готовые библиотеки из каталога release. Движок не собирался. Отдельные программы скомпилированы rustc с opt-level=2 во временном каталоге. Библиотеки разных крейтов могли быть собраны в разное время, их точное соответствие одному коммиту не установлено. Имена и суммы указаны ниже. Если поведение стенда расходится с текущей веткой, сначала проверить версии.
- `D:/Games/GlobalWarRust` — корень данных. Ресурсы только читались. Снимки обрабатывались в памяти. Тестовые модули Lua в отдельных подкаталогах временного каталога. Установка WorldSim сообщала об отсутствии gamemtl.xr и переходе на геометрическую классификацию. Выводы о простреливаемости конкретной растительности из этих серий делать нельзя.
- Оконная игра, отдельный сервер, сеть, реальное GPU-время и сутки игры в этой серии не запускались. Не измерены FPS приложения, рендер будущего КПК и полная стоимость сна с заданиями. Время внешних программ зависит от параллельной работы других сессий. Повторы с таймингами являются ориентирами для сопоставления, для бюджета релиза нужны повторные замеры без фоновых сборок, после прогрева и на целевых профилях.
- `life` включает 19 независимых созданий мира. На 1000 NPC срез 361 тик, 60 тиков прогрев. Метрика обычного тика исключает обновления ALife и обмер снаружи. Проверка движения и целей каждые 10 тиков выполняется после замера. Заданы нулевые временные бюджеты планирования и навигации, количественные настройки по умолчанию. `cover` выполняется отдельно, в его стоимость входит создание контрольных снимков. Не объединять время и счётчики независимых программ в одну трассу.
- `maptest` специально вызывает библиотеку с граничной вершиной внутри catch_unwind. Для повторения нужен режим с раскруткой стека. Перехваченный panic виден в сыром журнале. `logic` и `cover` используют поля конкретных версий секций. При смене схемы обновить разбор. `widgets` использует шрифт из тестовых ресурсов GWE и конструкцию окна из теста библиотеки. `cloud` включает функцию из `crates/gwe-app/src/cvars_app.rs` на отмеченном срезе. Опыты с реестром не меняют пользовательский архив.
- Исходные идентификаторы конкретных объектов, счётчики и времена ниже предназначены для сверки. SHA-256 исполняемых файлов фиксирует исходный прогон, при повторной линковке он может измениться.

## Чтение результатов

| Строки | Порядок данных |
|---|---|
| == | Программа, SHA-256 EXE, код возврата, секунды процесса, пиковый рабочий набор МиБ, тайм-аут, число замеченных фоновых процессов выбранных имён на старте |
| STAT, ACT, WRITE, FIELD, LUA, LONE | Ограничения показателей. Для ACT — этап, тик, здоровье, сила, радиация и игровые часы. FIELD — радиация, обнаружение NaN, обнаружение бесконечности. LUA — пары обращений, мс и сумма. LONE — тревоги, ранения, минимум HP после тика, выстрелы |
| ITEM, ITEMS | Секция, применимость, eat_health, boost_health_restore, boost_time, boost_bleeding_restore, boost_radiation_restore. Затем все определения, лечебные, из них прямые и длительные, два типа прочих, число сочетаний |
| GRAPH, SOURCE, STALE, BATCH, BOUND | Объём графа и достижимость. Для SOURCE — новый старт, цель, устаревшая и правильная дистанции, длина пути. Для BATCH — мс на 100 отдельных и один общий поиск, суммы расстояний. BOUND — вершина и полученное число соседей либо перехваченный отказ |
| LOGIC, DIFF | Вид входа, число шагов до загрузки, результат, тик мира, начало секции, курсор первого агента, число оценок схемы. DIFF — число разных байтов без хвоста счётчиков |
| WORLD | Карта, агенты, Hz, бой, ALife, тики, шаги ALife, первые пары тик/шаг, агенты с отрядом, приказом, целью, движением, живые, выстрелы, укрытия, паника, тревоги, слух, отказы LOS огня, максимальная задержка в тиках, цели своей команды / пробы с целью, число и p50/p95 обычных тиков, число и p50/max тиков ALife. Время в мс |
| OVERLAP, SKIP | Паника, covering, их пересечение по всем выборкам и разные агенты в пересечении. SKIP — карта, число шагов, dt, поиски, старты движения, занятия, уходы, простаивают, идут, занимают, мс |
| GFX, ARCH, CLOUD | Запрос разрешения, принятие, значение реестра, итог. ARCH — строки архива в памяти. CLOUD — пресет, качество, плотность, непрозрачность, скорость, тень, лимит слоёв |
| LANG, LOOK, ATLAS, EDIT | LANG — язык, файлы, ключи, дубли, предупреждения, добавления из сравниваемого языка, итог, символы, пустые строки, строки с U+FFFD, два времени чтения в мс. LOOK — итог по правилу XML, число и пример добавленных, первая пустая строка. ATLAS — размер, записи, страницы, байты, отказы, пропуски контура, мс. EDIT — длина, лимит и мс |

<details>
<summary>Готовые библиотеки, суффиксы файлов и SHA-256</summary>

```text
gwe_lua_api f478a6aefed936e6 71dde2a3cbb7db47e7f445144b1520967f42c680abec6db087ec589420b2bcd3
gwe_core 4ac105cf5d8516e5 663793e945e0480c5bf59e74a4ba3185df7249a748a69d3d30de8d45226a0261
gwe_render 8ecfda61d9adc954 d7b430cbe9ab7e8d33e2830e5de634dad0dde0b68b921c54253e52c6cb344750
gwe_items bc6b36fd37570790 4280c6179061d544f7c21ebe0a388fcb6eefa1d876caf0b5f51eb1c777088b55
gwe_alife 04ee27cd0d1a8bc9 97e13f5116a8f3bce7205eb7342c789d88f5a252fd3e650deca9e6e45464297f
gwe_world 418b1070edaacae0 7fdeb7b74cefc8c3c331078a076ef64a6d67f2c7ad151006db0307489ec307da
gwe_ui_xray 89343f855775638b 9519672821afb2bae3748b2fc40f2f4fe5875af48b2e5b29bd6548313e1225f9
gwe_ui 9d647bffb97e447b f3ddc63c66a3474ff7811cd78fc77d1bc5e4ad1487e13bc327113d540f69a701
gwe_configs ef38c203c8d6cf4c 50c9bcf35fba4dcf02cd636822b18945f9332f0b920b26430ebd1c1dab9280dd
gwe_assets a2edabab73893fb4 415619e261f0d990400e7715ee65371759883b6f6d00d11fc4dcc2cfccddcb32
gwe_sim 26282431bdd125c4 95707616131eb44000403942806d3c493dca8c52733709a5feb0af6857fb1c1c
```

</details>

<details>
<summary>Результаты 13 программ и проверка каталога карты</summary>

```text
== profile e63b53e8a512f274e8c46e5f727a3ae1e9813aacfdb754dc12c9ab9700874921 [0, 0.924, 1.81, false, 0]
STAT hp=1/0.5 sta=1/0.5
STAT after hit=0 healed=0.5
GFX 255 false 2048 2048
GFX 256 true 256 256
GFX 4096 true 4096 4096
GFX 4097 true 4097 4096
GFX 8192 true 8192 4096
GFX 8193 false 8192 4096
ARCH r_shadow_distance = 300
ARCH r_shadow_res = 8192
ARCH r_shadows = 1
== assets 2a77f57f3afe9732f76a9f876afbf6b1c8287b705c41a346fcec77ac7b99c48b [0, 0.958, 50.84, false, 2]
ITEM bread true 0.01 0 30 0 0
ITEM bandage false 0 0 5 0.02 0
ITEM antirad false 0 0 10 0 0.01
ITEM medkit true 0 0.01 10 0 0
ITEM medkit_army true 0 0.02 5 0 0
ITEM medkit_scientic true 0 0.01 10 0 0.01
ITEMS 1281 [14, 9, 6, 3, 4] 12
LTX 0 17133 None
LEVELS k00_marsh l01_escape l02_garbage l03_agroprom k01_darkscape l04_darkvalley l05_bar l06_rostok l07_military l08_yantar l09_deadcity l10_limansk l10_radar l10_red_forest l11_hospital l11_pripyat l12_stancia l12_stancia_2 l13_generators l03u_agr_underground l04u_labx18 l08u_brainlab l10u_bunker l12u_sarcofag l12u_control_monolith l13u_warlab zaton jupiter jupiter_underground pripyat labx8 k02_trucks_cemetery fake_start y04_pole predban
== maptest 642c394bbc81475dedd63519848dc302e6f0b7ae2a43cbdef4e1d87f70445cbb [0, 0.758, 4.71, false, 4]
GRAPH 5999 14833 35 5997
SOURCE 44 4204 Some(13940.191) Some(13919.699) 289
STALE None 289
BATCH 20.0369 0.1789 599498.688 599498.688
BATCH 20.2484 0.1800 599498.688 599498.688
BATCH 20.0033 0.1770 599498.688 599498.688
BATCH 19.7135 0.1767 599498.688 599498.688
BATCH 19.9000 0.1778 599498.688 599498.688
BOUND 5998 Ok(2)
BOUND 5999 Err(Any { .. })
BOUND 6000 Ok(0)
== logic a893165c2b62704f2c7beedf65ed35c542c325b61813d3935b3c36988301d1b9 [0, 4.511, 81.38, false, 0]
LOGIC control 0 Ok(()) tick=15 since=0 cursor=0 eval=240
LOGIC control 181 Ok(()) tick=15 since=0 cursor=0 eval=240
DIFF control 0
LOGIC none 0 Ok(()) tick=15 since=0 cursor=0 eval=0
LOGIC none 181 Ok(()) tick=15 since=152 cursor=0 eval=0
DIFF none 1538
LOGIC future 0 Ok(()) tick=15 since=600 cursor=0 eval=240
LOGIC future 181 Ok(()) tick=15 since=600 cursor=0 eval=240
DIFF future 0
== life 5738cc606944686c46703450ec9afb7e11c86794693c99b93dc2f4b51f9087ad [0, 49.044, 681.33, false, 1]
WORLD labx8 128 30 false true 91 2 [(1, 1), (61, 2)] 128 22 128 128 128 0 0 0 0 0 0 0 0/0 60 0.4845 3.7297 1 0.6686 0.6686
WORLD labx8 128 60 false true 181 4 [(1, 1), (61, 2), (121, 3)] 128 22 128 128 128 0 0 0 0 0 0 0 0/0 118 0.4936 3.9062 3 3.5411 4.4409
WORLD labx8 128 120 false true 361 7 [(1, 1), (61, 2), (121, 3)] 128 22 128 128 128 0 0 0 0 0 0 0 0/0 236 0.4144 3.3883 5 0.4584 3.3897
WORLD factory 128 60 false true 601 11 [(1, 1), (61, 2), (121, 3)] 128 21 128 128 128 0 0 0 0 0 0 0 0/0 531 0.4126 3.6151 10 0.8727 4.6244
WORLD factory 128 60 true true 601 11 [(1, 1), (61, 2), (121, 3)] 103 14 128 126 103 452 34 43 19 452 0 203 0/2972 531 0.3589 2.9789 10 0.5062 3.2940
WORLD labx8 128 60 false true 601 11 [(1, 1), (61, 2), (121, 3)] 128 21 128 128 128 0 0 0 0 0 0 0 0/0 531 0.5838 4.1585 10 0.6749 4.1967
WORLD labx8 128 60 true true 601 11 [(1, 1), (61, 2), (121, 3)] 89 18 128 128 89 619 56 65 84 619 0 155 0/4196 531 0.3522 3.7101 10 0.4986 1.9271
WORLD labx8 1000 60 false false 361 0 [] 0 0 1000 1000 1000 0 0 0 0 0 0 0 0/0 301 7.8644 9.7859 0 0.0000 0.0000
WORLD labx8 1000 60 false true 361 7 [(1, 1), (61, 2), (121, 3)] 600 99 1000 1000 1000 0 0 0 0 0 0 0 0/0 295 8.7518 11.6748 6 6.7074 10.3554
WORLD labx8 1000 60 true false 361 0 [] 0 0 1000 709 822 3941 346 384 704 2437 0 144 0/29311 301 3.0261 5.5907 0 0.0000 0.0000
WORLD labx8 1000 60 true true 361 7 [(1, 1), (61, 2), (121, 3)] 600 5 1000 759 823 3972 355 384 479 2451 0 144 0/28988 295 3.0549 6.8506 6 3.1839 5.8323
WORLD labx8 1000 60 false false 361 0 [] 0 0 1000 1000 1000 0 0 0 0 0 0 0 0/0 301 8.4610 11.1374 0 0.0000 0.0000
WORLD labx8 1000 60 false true 361 7 [(1, 1), (61, 2), (121, 3)] 600 99 1000 1000 1000 0 0 0 0 0 0 0 0/0 295 9.2062 12.4174 6 6.3342 9.7727
WORLD labx8 1000 60 true false 361 0 [] 0 0 1000 709 822 3941 346 384 704 2437 0 144 0/29311 301 2.9409 5.4562 0 0.0000 0.0000
WORLD labx8 1000 60 true true 361 7 [(1, 1), (61, 2), (121, 3)] 600 5 1000 759 823 3972 355 384 479 2451 0 144 0/28988 295 2.7431 6.1366 6 2.4747 3.5702
WORLD labx8 1000 60 false false 361 0 [] 0 0 1000 1000 1000 0 0 0 0 0 0 0 0/0 301 7.7350 9.8479 0 0.0000 0.0000
WORLD labx8 1000 60 false true 361 7 [(1, 1), (61, 2), (121, 3)] 600 99 1000 1000 1000 0 0 0 0 0 0 0 0/0 295 8.8636 10.7193 6 6.1481 9.3778
WORLD labx8 1000 60 true false 361 0 [] 0 0 1000 709 822 3941 346 384 704 2437 0 144 0/29311 301 2.9820 4.5651 0 0.0000 0.0000
WORLD labx8 1000 60 true true 361 7 [(1, 1), (61, 2), (121, 3)] 600 5 1000 759 823 3972 355 384 479 2451 0 144 0/28988 295 3.0323 6.4680 6 3.1430 3.8609
== cover ea38a801286cb7fa67bc7c4a3bb20b25bb365f3f786af65468dcf226f673e750 [0, 3.113, 59.62, false, 2]
OVERLAP 128 [426, 279, 163] 33
OVERLAP 1000 [3952, 2499, 1208] 250
== clock a1dfdc89cf56cbe2d51386ff6f4442a1be0271091366bdb19efdd38dafb0100a [0, 2.764, 103.21, false, 6]
ACT start 0 Ok(Str("1 / 1 / 0 / 0"))
WRITE Ok(Bool(true))
ACT before 120 Ok(Str("0.5 / 0.75 / 0.3 / 0"))
ACT fresh 120 Ok(Str("1 / 1 / 0.3 / 0"))
ACT loaded 120 Ok(Str("1 / 1 / 0.3 / 0"))
LUA 1 0.0576 Ok(Int(2))
LUA 100 1.1321 Ok(Int(200))
LUA 1000 8.8056 Ok(Int(2000))
LONE 10 4 80 0
== mirror eb96860c78df51709bf253a352c3be66464671efa07ddcd5b258ab31f841a8cf [0, 2.216, 79.23, false, 10]
ACT start 0 Ok(Str("1 / 1 / 0 / 0"))
WRITE Ok(Bool(true))
FIELD Ok(Str("0.4 / true / true"))
FIELD Ok(Str("0 / true / true"))
== sleep 34f70dbf44add0ba6966f9e887aa69a1106d601faa22c0960dc757047b88c844 [0, 0.821, 8.35, false, 3]
SKIP labx8 1 3600 100 98 0 0 2 98 0 0.0795
SKIP labx8 60 60 2007 2000 1997 1996 96 3 1 0.9739
SKIP labx8 3600 1 25364 25355 25354 25257 2 1 97 13.9964
SKIP labx8 7200 0.5 28530 28511 28509 28429 18 2 80 16.9492
SKIP factory 1 3600 100 98 0 0 2 98 0 0.3370
SKIP factory 60 60 2006 2000 1995 1994 94 5 1 5.4498
SKIP factory 3600 1 23797 23790 23786 23694 4 4 92 57.4066
SKIP factory 7200 0.5 27442 27391 27384 27306 15 7 78 65.8729
== cloud cff8ff8fac5c267617fb8d12ff14868f3f21ca84185067d6d1459f797abfa48d [0, 0.842, 1.81, false, 5]
CLOUD Rts Low 0.3 0.35 0.4 0 Some(1)
CLOUD Rts High 1 1 1 1 Some(1)
== lex e72816600aab9ada229ea807b91044c93c7833e5e65defcc07ff6c6f087d99cb [0, 0.926, 22.84, false, 0]
LANG rus 309 24693 194 0 31 24724 180 1 0 42.72 74.25
FONT Arial 197 0
ATLAS 16 180 1 4194304 0 0 0.838
ATLAS 32 360 1 4194304 0 0 0.680
ATLAS 48 540 1 4194304 0 0 0.946
ATLAS 48 540 1 4194304 0 0 0.009
LANG eng 309 23630 197 0 1094 24724 173 1 0 34.39 73.79
LANG ger 2 53 0 0 24643 24696 180 1 0 10.52 43.61
LANG pol 2 53 0 0 24640 24693 181 1 0 1.01 43.01
DUP 1 1 second
== widgets 5263dd219506e0cf057ee68531a5c20d0179ecf985cddeeace45af30b7543480 [0, 0.664, 5.41, false, 6]
FOCUS under=true tab=true
CLICK true
LIMIT АБВ АБ
ERASE [е]
EDIT 1024 0 0.0042
EDIT 1024 1024 0.0392
EDIT 4096 0 0.0153
EDIT 4096 4096 0.4180
EDIT 16384 0 0.0594
EDIT 16384 16384 5.8790
== lookup 0c77b98eda8df20b7ab1e118bd3e1e24966e6a7edddfcb6c787369304041a277 [0, 1.407, 22.74, false, 11]
LOOK rus 24724 31 Some("TGZ_anabiotic") Some("st_mutants_phrase_2_3")
LOOK eng 23630 0 None Some("st_mutants_phrase_2_3")
LOOK ger 23633 23580 Some("Auto") Some("st_mutants_phrase_2_3")
LOOK pol 23630 23577 Some("Auto") Some("st_mutants_phrase_2_3")
SCALE [1280.0, 720.0] 1 0.6666667
SCALE [1280.0, 720.0] 1.5 1
SCALE [1920.0, 1080.0] 1 1
SCALE [1920.0, 1080.0] 1.5 1.5
SCALE [2560.0, 1080.0] 1 1
SCALE [2560.0, 1080.0] 1.5 1.5
SCALE [3840.0, 2160.0] 1 2
SCALE [3840.0, 2160.0] 1.5 3
MAPS 358563b4f8035d08cc10b5a108d3da0f9cdb802ede7ca8da39c0d3935387339b 35 35 [] 9
RECT fake_start 10.0 20.0 10.0 20.0
RECT k02_trucks_cemetery 706.0 1382.0 1025.0 1703.3447270000001
RECT l09_deadcity -6.0 1220.0 248.0 1481.0
RECT predban 507.0 2334.0 842.0 2669.0
SPAWN f679868128dedc3fb721ef6c350e7148d7368aed6dbe409050e8c84022640948
FONT 4e2371bc0e4cf6983342e150412f140da79d674c9be0b56458401f581072ecd3
```

</details>

## Повторение

Сохранить блок в файл вне репозитория и запустить Python 3 с psutil из корня gwe без отключения assert. Нужны MSVC, rustc и готовый совместимый комплект зависимостей. Проверить пути, имена и суммы библиотек до запуска. Сохранить новый журнал и идентификатор среза, если файлы изменились. Программа сама создаёт временный каталог. Для повторной обработки уже полученных журналов достаточно импортов, путей src и base, функций read и sha и блока ANALYZE ONLY.

<details>
<summary>Внешний измеритель и исходники программ на Rust</summary>

```python
import os,sys,subprocess as sp,hashlib,time,json,re,tempfile,shutil,collections,itertools,struct,statistics,math,csv,io,psutil
from pathlib import Path
src=Path('D:/Games/GlobalWarRust')
mt=Path('D:/Games/gwe-targets/mt-session-20261227/release')
deps=mt/'deps'
def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()
def other():
 return [(p.pid,p.info['name']) for p in psutil.process_iter(['name']) if str(p.info['name']).lower() in {'gwe.exe','rustc.exe','cargo.exe','link.exe','cl.exe'}]
def out(key,s): (base/(key+'.txt')).write_text(s,encoding='utf-8')
def read(key):return (base/(key+'.txt')).read_text(encoding='utf-8')

base=Path(tempfile.mkdtemp(prefix='gwe104_')).resolve()
print(base)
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

assert rust('profile',r'''use gwe_lua_api::ActorState;
use gwe_core::cvars::{CVars,register_engine_cvars};
use gwe_render::shadow::ShadowSettings;
fn main(){
 let mut a=ActorState{hp:0.25,max_hp:0.5,stamina:0.25,max_stamina:0.5,..Default::default()};
 a.heal(1.);a.change_stamina(1.);println!("STAT hp={}/{} sta={}/{}",a.hp,a.max_hp,a.stamina,a.max_stamina);
 a.apply_damage(100.);println!("STAT after hit={} healed={}",a.hp,a.clone().heal(0.5));
 let mut reg=CVars::new();register_engine_cvars(&mut reg);
 for n in [255u32,256,4096,4097,8192,8193]{
 let result=reg.set("r_shadow_res",&n.to_string()).is_ok();let resolution:u32=reg.get("r_shadow_res").unwrap().parse().unwrap();
 println!("GFX {n} {result} {resolution} {}",ShadowSettings{resolution,..Default::default()}.sanitized().resolution);
 }
 let _=reg.set_from_cli("r_rspec","test.ltx").unwrap();
 for (k,v) in [("r_shadows","1"),("r_shadow_distance","300")]{reg.set(k,v).unwrap();}
 for line in reg.archive_text().lines().filter(|l|l.starts_with("r_shadow")||l.starts_with("r_rspec")){println!("ARCH {line}");}
}''','gwe_lua_api@f478a6aefed936e6 gwe_core@4ac105cf5d8516e5 gwe_render@8ecfda61d9adc954')
print(runexe('profile','profile',[],sec=60).strip()[-2400:])

assert rust('assets',r'''use gwe_items::ItemRegistry;
use gwe_configs::ConfigDb;
use gwe_alife::GameGraph;
use std::collections::BTreeSet;
fn main(){
 let arg=std::env::args().nth(1).unwrap();let root=std::path::Path::new(&arg);
 let items=ItemRegistry::load(root);let cfg=ConfigDb::load(root);
 let val=|sec:&str,k:&str|cfg.value(sec,k).unwrap_or("").trim().parse::<f32>().unwrap_or(0.);
 let mut set=BTreeSet::new();let mut cnt=[0usize;5];
 for d in items.defs(){
 let sec=&d.section;let h=d.is_healing_consumable();
 if h{cnt[0]+=1;if d.eat_health>0.{cnt[1]+=1;}if d.boost_health_restore>0.{cnt[2]+=1;}
 set.insert(format!("{}/{}/{}",d.eat_health,d.boost_health_restore,val(sec,"boost_time")));}
 if !h&&val(sec,"boost_bleeding_restore")!=0.{cnt[3]+=1;}
 if !h&&val(sec,"boost_radiation_restore")!=0.{cnt[4]+=1;}
 if ["medkit","medkit_army","medkit_scientic","bandage","bread","antirad"].contains(&sec.as_str()){
 println!("ITEM {sec} {h} {} {} {} {} {}",d.eat_health,d.boost_health_restore,val(sec,"boost_time"),val(sec,"boost_bleeding_restore"),val(sec,"boost_radiation_restore"));
 }
 }
 println!("ITEMS {} {cnt:?} {}",items.len(),set.len());
 let (g,_)=GameGraph::load_from_spawn_file(&root.join("gamedata/spawns/all.spawn")).unwrap();
 let listed=cfg.resolved_items("level_maps_single");println!("LTX {} {} {:?}",listed.len(),cfg.section_names().len(),cfg.value("labx8","global_rect"));
 println!("LEVELS {}",g.levels().iter().map(|l|l.name.as_str()).collect::<Vec<_>>().join(" "));
}''','gwe_items@bc6b36fd37570790 gwe_configs@ef38c203c8d6cf4c gwe_alife@04ee27cd0d1a8bc9')
print(runexe('assets','assets',[src],sec=85).strip()[-2400:])

assert rust('maptest',r'''use gwe_alife::{GameGraph,PathScratch};
use std::time::Instant;
fn main(){
 let root=std::env::args().nth(1).unwrap();let f=std::path::Path::new(&root).join("gamedata/spawns/all.spawn");
 let (g,_)=GameGraph::load_from_spawn_file(&f).unwrap();
 let v=g.vertex_count() as u32;let mut s=PathScratch::new(v as usize,g.edge_count());g.dijkstra(0,&mut s);
 let reachable:Vec<_>=(0..v).filter(|k|s.dist(*k).is_finite()).collect();
 println!("GRAPH {} {} {} {}",v,g.edge_count(),g.levels().len(),reachable.len());
 let goal=*reachable.iter().max_by(|a,b|s.dist(**a).total_cmp(&s.dist(**b))).unwrap();
 let mut out=vec![];g.path_from_scratch(0,goal,&s,&mut out).unwrap();
 let start=out[1];let wrong=g.path_from_scratch(start,goal,&s,&mut out);
 println!("SOURCE {start} {goal} {wrong:?} {:?} {}",g.shortest_path_distance(start,goal),out.len());
 let bad=g.path_from_scratch(0,v,&s,&mut out);
 println!("STALE {bad:?} {}",out.len());
 let idx:Vec<_>=(0..100).map(|i|reachable[i*reachable.len()/100]).collect();
 for _ in 0..5{
 let t=Instant::now();let a:f32=idx.iter().map(|j|g.shortest_path_distance(0,*j).unwrap()).sum();
 let ms=t.elapsed().as_secs_f64()*1000.;let t=Instant::now();
 g.dijkstra(0,&mut s);let b:f32=idx.iter().map(|j|s.dist(*j)).sum();
 println!("BATCH {ms:.4} {:.4} {a:.3} {b:.3}",t.elapsed().as_secs_f64()*1000.);
 }
 for j in [v-1,v,v+1]{println!("BOUND {j} {:?}",std::panic::catch_unwind(||g.neighbors(j).len()));}
}''','gwe_alife@04ee27cd0d1a8bc9')
print(runexe('maptest','maptest',[src],sec=50).strip()[-2400:])

assert rust('logic',r'''use gwe_sim::sim::{SimConfig,WorldSim};
use gwe_world::snapshot::{encode_container,parse_container};
fn main(){
 let cfg=SimConfig{root:std::env::args().nth(1).unwrap(),level:"labx8".into(),agents:128,hz:60,plan_budget_us:0,nav_budget_us:0,..Default::default()};
 let mut w=WorldSim::new(&cfg).unwrap();
 for _ in 0..15{w.tick();}
 let data=w.save_snapshot().unwrap();let orig=parse_container(&data).unwrap();
 let mut pieces:Vec<_>=orig.sections().iter().copied().filter(|(k,_)|*k!=7).collect();
 let no=encode_container(&orig.header,&pieces).unwrap();
 let mut future=orig.section(7).unwrap().to_vec();future[9..17].copy_from_slice(&600u64.to_le_bytes());
 pieces.push((7,&future));let shifted=encode_container(&orig.header,&pieces).unwrap();
 for (k,input) in [("control",&data),("none",&no),("future",&shifted)]{
  let mut logs=vec![];
  for n in [0,181]{
   let mut x=WorldSim::new(&cfg).unwrap();for _ in 0..n{x.tick();}
   let result=x.load_snapshot(input);let re=x.save_snapshot().unwrap();
   let snap=parse_container(&re).unwrap();let s=snap.section(7).unwrap();logs.push(s[..s.len()-24].to_vec());
   println!("LOGIC {k} {n} {result:?} tick={} since={} cursor={} eval={}",x.tick,u64::from_le_bytes(s[9..17].try_into().unwrap()),u32::from_le_bytes(s[45..49].try_into().unwrap()),x.counters.scheme_eval);
  }
  println!("DIFF {k} {}",logs[0].iter().zip(&logs[1]).filter(|(a,b)|a!=b).count());
 }
}''','gwe_world@418b1070edaacae0 gwe_sim@26282431bdd125c4')
print(runexe('logic','logic',[src],sec=70).strip()[-2400:])

assert rust('life',r'''use gwe_sim::sim::{SimConfig,WorldSim};
use std::time::Instant;
fn trial(level:&str,n:usize,hz:u32,combat:bool,alife:bool,steps:u32){
 let cfg=SimConfig{root:std::env::args().nth(1).unwrap(),level:level.into(),agents:n,hz,combat,alife,alife_squads:100,alife_rate:60,plan_budget_us:0,nav_budget_us:0,..Default::default()};
 let mut w=WorldSim::new(&cfg).unwrap();
 let mut regular=vec![]; let mut special=vec![];let mut seq=vec![];
 let mut same_team=0;let mut samples=0;let mut moved=vec![false;n];let mut prev=0;
 for i in 0..steps{
  let t=Instant::now();w.tick();let ms=t.elapsed().as_secs_f64()*1000.;
  let a=w.alife().map_or(0,|x|x.steps);
  if i>=hz{if a!=prev{special.push(ms)}else{regular.push(ms)}}
  if a!=prev&&seq.len()<3{seq.push((w.tick,a));}prev=a;
  if i%10==0{
   for j in 0..n{
    if w.agent_actual_speed(j).unwrap_or(0.)>0.05{moved[j]=true;}
    if let Some(k)=w.agent_combat_target(j){samples+=1;if w.agent_team(j)==w.agent_team(k){same_team+=1;}}
   }
  }
 }
 regular.sort_by(f64::total_cmp);special.sort_by(f64::total_cmp);
 let q=|a:&[f64],p:usize|if a.len()==0{0.}else{a[(a.len()-1)*p/100]};
 let s=w.combat_summary();
 let cnt=|f:fn(&WorldSim,usize)->bool|(0..n).filter(|&j|f(&w,j)).count();
 println!("WORLD {level} {n} {hz} {combat} {alife} {} {prev} {seq:?} {} {} {} {} {} {} {} {} {} {} {} {} {same_team}/{samples} {} {:.4} {:.4} {} {:.4} {:.4}",w.tick,
 cnt(|w,i|w.agent_squad(i).is_some()),cnt(|w,i|w.agent_has_order(i)),cnt(|w,i|w.agent_goal(i).is_some()),moved.iter().filter(|x|**x).count(),s.alive,w.counters.shots,s.covers,s.panics,s.squad_alerts,s.hear,s.los_rejected_fire,s.fire_ready_wait_max,regular.len(),q(&regular,50),q(&regular,95),special.len(),q(&special,50),q(&special,100));
}
fn main(){
 for h in [30,60,120]{trial("labx8",128,h,false,true,h*3+1);}
 for lv in ["factory","labx8"]{for b in [false,true]{trial(lv,128,60,b,true,601);}}
 for _ in 0..3{for b in [false,true]{for a in [false,true]{trial("labx8",1000,60,b,a,361);}}}
}''','gwe_sim@26282431bdd125c4')
print(runexe('life','life',[src],sec=180).strip()[-2400:])

assert rust('cover',r'''use gwe_sim::sim::{SimConfig,WorldSim};
use gwe_world::snapshot::parse_container;
fn main(){
 for n in [128usize,1000]{
 let mut w=WorldSim::new(&SimConfig{root:std::env::args().nth(1).unwrap(),level:"labx8".into(),agents:n,hz:60,combat:true,alife:true,alife_squads:100,alife_rate:60,plan_budget_us:0,nav_budget_us:0,..Default::default()}).unwrap();
 let mut totals=[0usize;3];let mut overlap=vec![false;n];
 for _ in 0..36{
  for _ in 0..10{w.tick();}
  let bytes=w.save_snapshot().unwrap();let s=parse_container(&bytes).unwrap().section(6).unwrap();
  let int=|a:&[u8]|u32::from_le_bytes(a[..4].try_into().unwrap());
  assert_eq!(int(s),3);assert_eq!(int(&s[17..]) as usize,n);
  let mut c=[0usize;3];
  for (j,a) in s[21..].chunks_exact(84).take(n).enumerate(){
   if a[0]==0{continue;}
   let until=|k:usize|u64::from_le_bytes(a[k..k+8].try_into().unwrap())>w.tick;
   let panic=a[50]!=0&&until(51);let cover=a[49]!=0&&a[59]!=0&&until(60);
   if panic{c[0]+=1;}if cover{c[1]+=1;}if cover&&panic{c[2]+=1;overlap[j]=true;}
  }
  let r=w.combat_summary();assert_eq!((r.panicking,r.covering),(c[0],c[1]));
  for k in 0..3{totals[k]+=c[k];}
 }
 println!("OVERLAP {n} {totals:?} {}",overlap.iter().filter(|x|**x).count());
 }
}''','gwe_world@418b1070edaacae0 gwe_sim@26282431bdd125c4')
print(runexe('cover','cover',[src],sec=85).strip()[-2400:])

assert rust('clock',r'''use gwe_sim::sim::{SimConfig,WorldSim};
use std::fs;
fn trace(w:&WorldSim,tag:&str){
 let lua=w.lua().unwrap();
 println!("ACT {tag} {} {:?}",w.tick,lua.eval("return tostring(db.actor.health)..' / '..tostring(db.actor.power)..' / '..tostring(db.actor.radiation)..' / '..tostring(game.time())"));
}
fn main(){
 let p=std::env::current_dir().unwrap();let dir=p.join("gamedata/scripts/clocktest");
 fs::create_dir_all(&dir).unwrap();fs::write(dir.join("main.lua"),"return {}").unwrap();
 let cfg=SimConfig{root:std::env::args().nth(1).unwrap(),level:"labx8".into(),agents:16,hz:60,lua_module:Some("clocktest".into()),lua_root:Some(p.to_string_lossy().replace(char::from(92),"/")),plan_budget_us:0,nav_budget_us:0,..Default::default()};
 let mut w=WorldSim::new(&cfg).unwrap();
 trace(&w,"start");
 println!("WRITE {:?}",w.lua().unwrap().eval("db.actor.health=-0.5;db.actor.power=-0.25;db.actor.radiation=0.3;return true"));
 for _ in 0..120{w.tick();}trace(&w,"before");
 let snap=w.save_snapshot().unwrap();let other=WorldSim::from_snapshot(&cfg,&snap).unwrap();trace(&other,"fresh");
 w.load_snapshot(&snap).unwrap();trace(&w,"loaded");
 for n in [1,100,1000]{let t=std::time::Instant::now();let r=w.lua().unwrap().eval(&format!("local v=0; for i=1,{n} do v=v+db.actor.health+db.actor.power end;return v"));println!("LUA {n} {:.4} {r:?}",t.elapsed().as_secs_f64()*1000.);}
 let mut a=WorldSim::new(&SimConfig{agents:1,lua_module:None,..cfg}).unwrap();
 let mut min=100.0f32;for _ in 0..12000{a.tick();min=min.min(a.agent_hp(0));}
 println!("LONE {} {} {min} {}",a.counters.alerts,a.counters.wounds,a.counters.shots);
}''','gwe_sim@26282431bdd125c4')
print(runexe('clock','clock',[src],sec=85).strip()[-2400:])

assert rust('mirror',r'''use gwe_sim::sim::{SimConfig,WorldSim};
use std::fs;
fn trace(w:&WorldSim,tag:&str){
 let lua=w.lua().unwrap();
 println!("ACT {tag} {} {:?}",w.tick,lua.eval("return tostring(db.actor.health)..' / '..tostring(db.actor.power)..' / '..tostring(db.actor.radiation)..' / '..tostring(game.time())"));
}
fn main(){
 let p=std::env::current_dir().unwrap();let dir=p.join("gamedata/scripts/mirrortest");
 fs::create_dir_all(&dir).unwrap();fs::write(dir.join("main.lua"),"return {on_load=function() db.actor.radiation=0 end}").unwrap();
 let cfg=SimConfig{root:std::env::args().nth(1).unwrap(),level:"labx8".into(),agents:16,hz:60,lua_module:Some("mirrortest".into()),lua_root:Some(p.to_string_lossy().replace(char::from(92),"/")),plan_budget_us:0,nav_budget_us:0,..Default::default()};
 let mut w=WorldSim::new(&cfg).unwrap();
 trace(&w,"start");
 println!("WRITE {:?}",w.lua().unwrap().eval("db.actor.radiation=0.4;db.actor.bleeding=0/0;db.actor.satiety=math.huge;return true"));
 for _ in 0..3{w.tick();}
 let show=|w:&WorldSim|println!("FIELD {:?}",w.lua().unwrap().eval("return tostring(db.actor.radiation)..' / '..tostring(db.actor.bleeding~=db.actor.bleeding)..' / '..tostring(db.actor.satiety==math.huge)"));
 show(&w);
 match w.save_snapshot(){Ok(snap)=>match WorldSim::from_snapshot(&cfg,&snap){Ok(other)=>show(&other),Err(e)=>println!("LOAD {e}")},Err(e)=>println!("SAVE {e}")}
}''','gwe_sim@26282431bdd125c4')
print(runexe('mirror','mirror',[src],sec=50).strip()[-1000:])

assert rust('sleep',r'''use gwe_sim::alife_bridge::AlifeBridge;
use gwe_assets::AssetRoot;
fn main(){
 let p=AssetRoot::open(std::env::args().nth(1).unwrap()).unwrap();
 for l in ["labx8","factory"]{
  for (n,dt) in [(1,3600.0),(60,60.),(3600,1.),(7200,0.5)]{
   let mut b=AlifeBridge::build(&p,l,100).unwrap();
   let t=std::time::Instant::now();
   for _ in 0..n{b.step([0.;3],dt);}
   let ms=t.elapsed().as_secs_f64()*1000.;let s=b.world.stats();
   println!("SKIP {l} {n} {dt} {} {} {} {} {} {} {} {:.4}",s.target_searches,s.movements_started,s.occupations,s.departures,s.squads_idle,s.squads_moving,s.squads_occupying,ms);
  }
 }
}''','gwe_assets@a2edabab73893fb4 gwe_sim@26282431bdd125c4')
print(runexe('sleep','sleep',[src],sec=85).strip()[-2400:])

assert rust('cloud',r'''use gwe_core::cvars::{CVars,register_engine_cvars};
use gwe_render::clouds::*;
pub fn cloud_overrides_from_cvars(registry: &CVars) -> CloudOverrides {
    let mut ov = CloudOverrides::default();
    let enabled = registry.get_bool("r_clouds").unwrap_or(true);
    let mode = registry.get_enum("r_clouds_mode").unwrap_or("auto");
    if !enabled {
        let _ = ov.set_mode("off");
    } else if !mode.eq_ignore_ascii_case("auto") {
        let _ = ov.set_mode(mode);
    }
    ov.density_scale = Some(registry.get_f32("r_cloud_density").unwrap_or(1.0));
    ov.opacity_scale = Some(registry.get_f32("r_cloud_opacity").unwrap_or(1.0));
    let shadow = registry.get_bool("r_cloud_shadow").unwrap_or(true);
    let strength = registry.get_f32("r_cloud_shadow_strength").unwrap_or(1.0);
    ov.shadow_strength_scale = Some(if shadow { strength } else { 0.0 });
    ov.speed_scale = Some(registry.get_f32("r_cloud_speed").unwrap_or(1.0));
    ov.scale = Some(registry.get_f32("r_cloud_scale").unwrap_or(1.0));
    ov.quality = CloudQuality::parse(registry.get_enum("r_clouds_quality").unwrap_or("high"));
    ov
}
fn main(){
 let mut reg=CVars::new();register_engine_cvars(&mut reg);
 reg.set_from_cli("r_clouds","1").unwrap();reg.set_from_cli("r_clouds_mode","rts").unwrap();
 let mut direct=CloudOverrides::default();direct.set_mode("rts").unwrap();
 for ov in [direct,cloud_overrides_from_cvars(&reg)]{
 let mut s=CloudSettings::default();ov.apply(&mut s);
 println!("CLOUD {:?} {:?} {} {} {} {} {:?}",s.preset,s.quality,s.density_scale,s.opacity_scale,s.speed_scale,s.shadow_strength_scale,s.max_layers);
 }
}''','gwe_core@4ac105cf5d8516e5 gwe_render@8ecfda61d9adc954')
print(runexe('cloud','cloud',[],sec=60).strip()[-1240:])

assert rust('lex',r'''use gwe_ui_xray::{StringTable,FontBook,TextShaper};
use std::time::Instant;
use std::collections::BTreeSet;
fn main(){
 let arg=std::env::args().nth(1).unwrap();let root=std::path::Path::new(&arg);
 for l in ["rus","eng","ger","pol"]{
  let t=Instant::now();let a=StringTable::load(root,l);let ms=t.elapsed().as_secs_f64()*1000.;
  let t=Instant::now();let b=StringTable::load_with_fallback(root,l,if l=="rus"{"eng"}else{"rus"});
  let ms2=t.elapsed().as_secs_f64()*1000.;
  let mut chars=BTreeSet::new();let mut empty=0;let mut broken=0;
  for id in b.ids(){let s=b.translate(id);if s.trim().is_empty(){empty+=1;}if s.contains(char::REPLACEMENT_CHARACTER){broken+=1;}chars.extend(s.chars().filter(|c|!c.is_control()));}
  println!("LANG {l} {} {} {} {} {} {} {} {empty} {broken} {:.2} {:.2}",a.files_loaded,a.len(),a.duplicates,a.warnings.len(),b.fallback_added,b.len(),chars.len(),ms,ms2);
  if l!="rus"{continue}
  let book=FontBook::load(root,l);
  let mut cache=TextShaper::new(&book);
  let Some(f)=book.get("medium").or_else(||book.iter().map(|(_,f)|f).find(|f|book.file_for(&f.family).is_some())) else{continue};
  println!("FONT {} {} {}",f.family,book.sections,book.missing_families.len());
  for i in [1,2,3,3]{
    let t=Instant::now();let mut none=0;
    for &ch in &chars{if cache.glyph(&f.family,i as f32*16.,ch).is_none(){none+=1;}}
    println!("ATLAS {} {} {} {} {} {} {:.3}",i*16,cache.glyph_cache_len(),cache.page_count(),cache.atlas_bytes(),none,cache.missing_outlines,t.elapsed().as_secs_f64()*1000.);
  }
 }
 let mut tab=StringTable::empty("rus");tab.insert("a","first");tab.insert("a","second");println!("DUP {} {} {}",tab.len(),tab.duplicates,tab.translate("a"));
}''','gwe_ui_xray@89343f855775638b')
print(runexe('lex','lex',[src],sec=70).strip()[-2400:])

assert rust('widgets',r'''use gwe_ui::*;
fn test_theme()->Theme{let mut t=Theme::default();t.tokens.font_family="DroidSans".into();t}
fn test_shaper()->TextShaper{
 let mut b=FontBook::new();b.add("DroidSans",std::fs::read(std::env::args().nth(1).unwrap()).unwrap());TextShaper::new(b)
}
fn lay(e:&mut LayoutEngine,t:&UiTree,s:&mut TextShaper)->UiLayout{e.layout(t,s,[1920.,1080.],1.).clone()}
fn main(){
 let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let under_btn = tree.button(
        root,
        "Under",
        NodeProps::new()
            .anchor(Anchor::top_left().with_offset(100.0, 100.0))
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let modal = tree.modal(
        root,
        ModalData::new(false).close_on_backdrop(true),
        NodeProps::new()
            .anchor(Anchor::top_left())
            .size(Dimension::pct(100.0), Dimension::pct(100.0)),
    );
    let modal_btn = tree.button(
        modal,
        "OK",
        NodeProps::new()
            .anchor(Anchor::center())
            .size(Dimension::dp(120.0), Dimension::dp(40.0)),
    );
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = lay(&mut engine, &tree, &mut shaper);
 assert!(layout.is_visible(under_btn));tree.set_focus(Some(under_btn));tree.take_actions();assert!(tree.set_modal_open(modal,true));
 let layout=lay(&mut engine,&tree,&mut shaper);
 println!("FOCUS under={} tab={}",tree.focused()==Some(under_btn),tree.focus_order(&layout)==vec![modal_btn]);
 tree.handle_event(UiEvent::Key{key:UiKey::Enter,pressed:true},&layout);
 println!("CLICK {}",tree.take_actions().iter().any(|a|matches!(a,UiAction::Click(id) if *id==under_btn)));
 let mut f=EditBoxData::new("АБВ").max_chars(2);let pre=f.text.clone();f.set_text("АБВ");
 println!("LIMIT {pre} {}",f.text);
 let mut f=EditBoxData::new("е́");f.backspace();println!("ERASE [{}]",f.text);
 for n in [1024,4096,16384]{let text="Ж".repeat(n);
 for cap in [0,n]{let mut v=vec![];for _ in 0..7{
 let mut f=EditBoxData::new("").max_chars(cap);
 let t=std::time::Instant::now();f.insert_str(&text);v.push(t.elapsed().as_secs_f64()*1000.);
 assert_eq!(f.text.len(),n*2);}
 v.sort_by(f64::total_cmp);println!("EDIT {n} {cap} {:.4}",v[3]);
 }}
}''','gwe_ui@9d647bffb97e447b')
print(runexe('widgets','widgets',[Path('crates/gwe-ui/tests/fixtures/DroidSans.ttf').resolve()],sec=60).strip()[-2400:])

assert rust('lookup',r'''use gwe_ui_xray::StringTable;
use gwe_ui::UiScale;
fn main(){
 let arg=std::env::args().nth(1).unwrap();let root=std::path::Path::new(&arg);
 for l in ["rus","eng","ger","pol"]{
 let a=StringTable::load(root,l);
 let b=if l=="eng"{a.clone()}else{StringTable::load_with_fallback(root,l,"eng")};
 let extra:Vec<_>=b.ids().into_iter().filter(|id|a.resolve(id).is_none()).collect();
 let empty:Vec<_>=b.ids().into_iter().filter(|id|b.translate(id).trim().is_empty()).collect();
 println!("LOOK {l} {} {} {:?} {:?}",b.len(),extra.len(),extra.first(),empty.first());
 }
 for vp in [[1280.,720.],[1920.,1080.],[2560.,1080.],[3840.,2160.]]{
 for k in [1.,1.5]{let sc=UiScale::from_viewport(vp,k);println!("SCALE {vp:?} {k} {}",sc.scale);}
 }
}''','gwe_ui_xray@89343f855775638b gwe_ui@9d647bffb97e447b')
print(runexe('lookup','lookup',[src],sec=85).strip()[-1240:])

# ANALYZE ONLY
tags=["profile","assets","maptest","logic","life","cover","clock","mirror","sleep","cloud","lex","widgets","lookup"]
def result(k):
 return chr(10).join(l for l in read(k).splitlines() if l.startswith(('STAT ','GFX ','ARCH ','ITEM','LEVELS ','LTX ','GRAPH ','BOUND ','BATCH ','SOURCE ','STALE ','LOGIC ','DIFF ','WORLD ','OVERLAP ','ACT ','WRITE ','LUA ','LONE ','FIELD ','SKIP ','CLOUD ','LANG ','FONT ','ATLAS ','DUP ','FOCUS ','CLICK ','LIMIT ','ERASE ','EDIT ','LOOK ','SCALE ')))
for k in tags:
 print('==',k,sha(base/(k+'.exe')),read(k+'.stat'))
 print(result(k))
p=src/'gamedata/configs/game_maps_single.ltx'
maps={}
for line in p.read_bytes().decode('cp1251',errors="replace").splitlines():
 l=line.split(';',1)[0].strip()
 if l.startswith('['): cur=l[1:].split(']')[0].strip().lower();maps[cur]={}
 elif '=' in l:
  k,x=l.split('=',1);maps[cur][k.strip().lower()]=x.strip()
levels=set(maps["level_maps_single"]);graph=set(next(l for l in read("assets").splitlines() if l.startswith("LEVELS ")).split()[1:])
print('MAPS',sha(p),len(levels),len(graph),sorted(graph^levels),sum(maps[k].get("pda_map_layer")=="underground" for k in levels))
for k in sorted(levels):
 layer=maps[k].get('pda_map_layer','')
 a,b,c,d=[float(v) for v in maps[k]['global_rect'].split(',')]
 if c<=a or d<=b or a<0 or b<0 or c>1024 or d>2634:print('RECT',k,a,b,c,d)
print("SPAWN",sha(src/'gamedata/spawns/all.spawn'))
print("FONT",sha(Path('crates/gwe-ui/tests/fixtures/DroidSans.ttf')))
```

</details>
