# Viewmodel: риг HUD-оружия и решатель `aim_offset_to_center` (`gwe-viewmodel`)

Крейт `crates/gwe-viewmodel` — направление A плана 47 (`plans/47-attachments-viewmodel.md`
§2A): риг HUD-оружия и **своя** детерминированная реализация авто-оффсета прицела к центру
экрана (требование владельца в `plans/46-xray16-gameplay-brief.md`, «Авто-оффсет прицела к
центру экрана (`WPN_SCOPE`)»). Код xray-16 не переносился: семантика цепочки и режимов
поворота повторена по описанию (`Weapon.cpp:6093-6343`), математика выведена заново.

**Файлы:** `crates/gwe-viewmodel/src/{lib,bones,camera,rig,solver,cache}.rs` (чистая
математика, зависимости — только `glam = "0.34"`; `dev-dependencies` — `gwe-anim`,
`gwe-assets-xray` для тестов на реальных OGF), `tests/{synthetic,real_assets,microbench}.rs`.

## 1. Модель и API

| Тип | Что описывает |
|---|---|
| `HudCamera` | Перспективная HUD-камера: `world`/`view`, `fov_y` (рад), `aspect`; `project_view`/`project` → NDC x/y |
| `BoneTransforms` | Трейт «имя кости → глобальная (модельная) матрица»; реализации: `BoneTable` (линейный поиск без аллокаций, имена в нижнем регистре), `EmptyBones`, любое замыкание `Fn(&str) -> Option<Mat4>` |
| `ViewModelRig` | Корень HUD-предмета (`item_root`), поправки (`correct_offset`, `correct_rot` HPB), `base_rot` (поворот кисти/анкора для выходного `rot`), опциональная родительская кость оружия (`parent_bone`) |
| `ScopeMount` | Трансформ аддона (`addon_item_pos`), имена костей прицела (`aim_bone` = `wpn_scope`, `secondary_bone` = `wpn_scope_2`, `laser_bone` = `dot`), `aim_z_rot`, `roll`, `inverted` (`inverted_attachment`), `need_calc_with_rot` |
| `AimSlot` | `Primary` / `Secondary` (второй зум) / `Laser` (ЛЦУ `dot`) |
| `AimParams` | `slot`, `rotation_mode`, `target_depth` (0.5 м), `depth_scale` (1.0), `blend` (0…1), `laser_trim` |
| `AimOffset` | Результат: `offset` (сдвиг корня рига в cam_base), `rot` (HPB-вектор поворота рига), `scope_world`, `scope_view`, `ndc` (до), `applied_ndc` (после), `rotation_shift`, `target_depth`, `parent_bone_found`, `status` |
| `AimStatus` | `Solved`, `Manual` (ручная поправка ЛЦУ), `Inactive`, `MissingBone`, `BehindCamera`, `InvalidCamera`, `NonFinite` |
| `AimKey` / `AimCache` | Ключ кэша (ревизии рига/маунта/камеры, матрица камеры, fov/aspect, параметры) и мемоизация: `get_or_solve(key, solve)` |
| `AimBlend` | Плавный hip↔aim: `update(dt, aiming)` → `smoothstep`-вес, `is_active()` — гейт нулевой стоимости |

Точка входа: `aim_offset_to_center(camera, rig, mount, weapon_bones, addon_bones, params) ->
AimOffset`. Вспомогательное: `aim_bone_world` (мировая матрица кости по цепочке),
`applied_item_root` / `offset_world_delta` (применение оффсета к корню рига),
`project_after_offset` (независимая перепроверка проекции), `hpb_to_quat`/`hpb_to_mat4`
(HPB как в X-Ray `setHPB` и `gwe-anim::skeleton::bind_local_from_ik`).

## 2. Соглашения о координатах

* Математика — `glam`, векторы-столбцы, правая система.
* **Камера (локальное пространство):** `+X` вправо, `+Y` вверх, **`-Z` вперёд** (направление
  взгляда). `HudCamera::world` переводит локальные точки камеры в мир, `view = world.inverse()`.
* **NDC:** `f = 1 / tan(fov_y / 2)`, `x_ndc = (x_view * f / aspect) / -z_view`,
  `y_ndc = (y_view * f) / -z_view`. Совпадает с x/y у
  `glam::camera::rh::proj::opengl::perspective` (и `directx`/`vulkan`: отличается только
  clip-z, решатель его не использует). Центр экрана — `(0, 0)`.
* **cam_base space** — система, в которой выражается `offset`: локальная система камеры,
  предварительно повёрнутая на aim-поворот `R` (`cam_base_rot = R`), как `cam_base_transform =
  hud_cam * rotation_matrix` в X-Ray. Для `RotationMode::Off` — сама система камеры.
* **HPB** (`correct_rot`, `base_rot`, `rot`): `hpb_to_mat4(h, p, b)` — та же сборка, что в
  `gwe-anim` (`setHPB`); банк `b` = поворот вокруг `Z` на `-b`, курс `h` — вокруг `Y` на `-h`,
  тангаж `p` — вокруг `X` на `-p`. Это позволяет смешивать HPB из HUD-конфигов с матрицами
  костей `gwe-anim` без смены знаков.

## 3. Цепочка и точное условие центра

Цепочка до кости прицела (аналог `CWeapon::get_aim_offset_to_center`):

```
p_world = item_root                              (корень HUD-модели оружия)
        * T(correct_offset) * R_hpb(correct_rot) (локальная поправка рига)
        * [R(aim_z_rot + roll)]                  (aim-поворот, rig-local; только RotationMode::Exact)
        * [parent_bone оружия]                   (опционально; нет кости → крепление к корню, как в X-Ray)
        * addon_item_pos                         (трансформ модели аддона в системе родителя)
        * scope_bone                             (глобальная матрица wpn_scope / wpn_scope_2 / dot)
        * (0,0,0)
```

`p_view = view * p_world`, глубина `depth = -p_view.z > MIN_DEPTH`.

**Условие центра:** `project(cam * p_world') == (0, 0)`, где
`p_world' = p_world + camera_rotation * R * offset`. Решатель:

```
d        = depth + depth_scale * (target_depth - depth)      // lerp(depth, target_depth, depth_scale)
t_view   = (0, 0, -d)
offset   = R^-1 * (t_view - p_view)                          // cam_base-local сдвиг корня рига
world_d  = camera_rotation * R * offset                      // куда сдвинуть item_root
```

После применения `p_view' = p_view + R * offset = t_view`, поэтому `x = y = 0` и проекция
равна NDC `(0, 0)` **точно** при любых `depth_scale`, `target_depth`, FOV и аспекте; `d`
ограничивается снизу `2 * MIN_DEPTH` (2 мм), чтобы точка оставалась перед камерой.
`applied_ndc` в `AimOffset` — это не копия цели, а пересчёт проекции сдвинутой цепочки.

**Глубина.** `depth_scale` — доля перехода от текущей глубины к номинальной
`target_depth` (0.5 м): `1.0` — прицел ровно на 0.5 м; `0.0` — глубина сохраняется,
центрируются только x/y; `0.2` — эквивалент xray-хака `0.2 * coff` без жёсткой константы.
На центр по x/y `depth_scale` не влияет никогда.

**Поворот (`RotationMode`).**

* `Off` — aim-поворота нет, `cam_base_rot = I`, `rotation_shift = 0`.
* `Exact` (по умолчанию) — `R = Rz(-(aim_z_rot + roll))` входит в цепочку (сдвигает кость
  прицела), `offset` решается для повёрнутой цепочки в `cam_base = camera * R`. Точно.
* `Compensated` — аналог `need_calc_with_rot` X-Ray: цепочка считается **без** `R` (поворот
  приходит из внешней aim-позы/базового кадра), `offset` выражается в повёрнутом `cam_base`.
  Разница «с поворотом / без» — в `AimOffset::rotation_shift` (`p_with - p_no` в cam_base),
  и `offset_exact - offset_compensated == -rotation_shift`. `ScopeMount::rotation_mode()` и
  `AimParams::for_mount(&mount)` отображают флаг данных `need_calc_with_rot` в режим.

**Поправки и roll.** `correct_offset`/`correct_rot` входят в цепочку и в `rot`;
`inverted` добавляет π к roll (`total_roll = roll + π`), `aim_z_rot` и roll складываются.

**ЛЦУ (`dot`).** `AimSlot::Laser` без `laser_trim` центрирует кость `dot` точно так же, как
прицел. С `AimParams::laser_trim = Some(LaserTrim::XRAY_DOT)` возвращаются ручные значения
X-Ray `(-0.04, -0.04, 0)` / `(0, 0, -0.2)` (`status = Manual`); кость при этом не нужна.

**Blend и кэш.** `AimParams::blend = smoothstep(w)` масштабирует `offset` и `rot`;
`applied_ndc` пересчитывается по масштабированному сдвигу. `AimBlend::is_active() == false`
(не целимся и вес 0) — решатель не вызывается вовсе; при неизменном ключе `AimCache`
возвращает кэш (сравнение ключа). Ключ включает `rig_rev`, `mount_rev`, `camera_rev`,
матрицу камеры (16 f32 по битам), fov/aspect, `slot`, `rotation_mode`, `target_depth`,
`depth_scale`, `blend`, `laser_trim` — смена attach/detach, зума, кадра idle, FOV/аспекта
или позы камеры инвалидирует автоматически.

**Фолбэки (без паники и без NaN).** Нет кости/имени слота или нефинитная матрица →
`status = MissingBone`, `offset = rot = 0`; кость на плоскости камеры или за ней →
`BehindCamera`; невалидная камера → `InvalidCamera`; нефинитные `target_depth`/`depth_scale`
→ «сохранить глубину»; нефинитный результат → `NonFinite`. `AimOffset::inactive()` /
`AimOffset::ZERO` — нулевой оффсет для выключенного прицеливания.

## 4. Отличия от xray-16

| Аспект | xray-16 | `gwe-viewmodel` |
|---|---|---|
| Глубина | `world_center_correction`, затем `z *= 0.2 * coff` (жёсткий хак) | `d = lerp(depth, target_depth, depth_scale)`, `target_depth`/`depth_scale` — параметры |
| Центр | разница до `hud_cam.c + hud_cam.k * 0.5` в локальных координатах `cam_base` | точное условие `project == (0,0)`, проверяется пересчётом (`applied_ndc`, `project_after_offset`) |
| Поворот | `Rz(-aim_z_rot)` в цепочке + вычитание «с/без» (`need_calc_with_rot`) | явные режимы `Off`/`Exact`/`Compensated`, разница доступна как `rotation_shift` |
| Вторичный зум / ЛЦУ | `wpn_scope_2` вторым проходом, `dot` — ручные константы | `AimSlot` + `LaserTrim` (данные), точный расчёт по любой кости |
| Нет родительской кости | крепление к корню (молча) | крепление к корню + флаг `parent_bone_found` |
| Инвалидация | вызовы из `InitAddons`/`UpdateAddons...`, обновление в `calc_transform` каждые 10 кадров | ключ кэша (`AimKey`) + `AimBlend::is_active` (нулевая цена в hip) |
| Скелет | `IKinematics` движка | абстракция `BoneTransforms` (таблица, замыкание, `gwe-anim`) |

## 5. Тесты и результаты

`cargo test --offline -p gwe-viewmodel` — **33 теста** (17 unit + 12 `tests/synthetic.rs` +
3 `tests/real_assets.rs` + 1 `tests/microbench.rs`) + 1 doc-test; все зелёные, предупреждений
компилятора нет.

**Синтетика (`tests/synthetic.rs`)** — 12 тестов, в т.ч. 500 случайных цепочек (случайные
камера с yaw/pitch/roll и позицией, поворот корня рига, поправки, `base_rot`, родительская
кость, `addon_item_pos`, `aim_z_rot`, roll, случайный поворот кости прицела). Каждый
решённый случай проверяется тремя способами: `applied_ndc`, `project_after_offset` и
повторная проекция после сдвига `item_root`, плюс повторное решение (остаток по x/y ≤ 2e-4,
по глубине — по формуле `depth_scale`). Допуск центра — `1e-4` NDC; фактически ~1e-7.
Отдельные тесты: `parent_bone` есть/нет, `aim_z_rot` во всех трёх режимах, `inverted`/roll,
вторичная кость и отсутствие слотов, ЛЦУ `dot` (точный и ручной `XRAY_DOT`),
`depth`/`depth_scale` (9 комбинаций), `blend` (монотонность, clamp), FOV 20…110° × аспект
1:1…21:9 (30 комбинаций), все фолбэки (нет кости, NaN/Inf в матрицах, за камерой, битая
камера), детерминизм (1000 повторов — побитово одинаковый результат) и отсутствие дрейфа
(64 цикла «применить → пересчитать», остаток ≤ 2e-4).

**Реальные OGF (`tests/real_assets.rs`, read-only `GlobalWar/gamedata/meshes/dynamics/weapons/**`)**
— загрузка через `gwe-assets-xray` (`OgfFile::parse`) + `gwe-anim`
(`Skeleton::from_ogf`, `LocalPose::bind`, `compute_global_matrices`), поза покоя (rest pose),
риг в HUD-пространстве: `item_root = translate(0.12, -0.10, -0.32) * rot(-0.06, 0.04, 0.03)`,
камера — identity, FOV 60°, аспект 16:9, `AimParams::default()` (`target_depth = 0.5`,
`depth_scale = 1.0`). Все кости найдены, допуск 1e-4 NDC выполнен:

| Модель | Кости | Кость | `scope_world` | NDC до | `offset` (cam_base) | NDC после | Остаток после повтора |
|---|---|---|---|---|---|---|---|
| `wpn_bas\wpn_ak74u_isg\wpn_ak74u_isg_aimpoint_hud.ogf` | 14 (IkData) | `wpn_scope` | (0.09100, -0.01697, -0.27380) | (+0.32382, -0.10736) | (-0.09100, +0.01697, -0.22620) | (0, 0) | 0 |
| `wpn_bas\wpn_ak74_isg\wpn_ak74_isg_hud.ogf` | 14 (IkData) | `wpn_scope` | (0.09100, -0.01697, -0.27380) | (+0.32382, -0.10736) | (-0.09100, +0.01697, -0.22620) | (0, 0) | 0 |
| `wpn_9a91\wpn_9a91.ogf` | 5 (IkData) | `wpn_scope` | (0.10807, 0.11929, -0.23274) | (+0.45237, +0.88778) | (-0.10807, -0.11929, -0.26726) | (0, 0) | 3.7e-9 |
| `wpn_addon_world_models\wpn_scope_bossxe_world.ogf` + родительская кость `wpn_body` из `wpn_9a91.ogf`, `addon_item_pos` синтетический, `aim_z_rot = 0.12` | 5 | `wpn_scope_2` (второй зум) | (0.14004, 0.13241, -0.32696) | (+0.41730, +0.70142) | (-0.12319, -0.14822, -0.17304) | (+5.8e-8, +5.2e-8) | 4.2e-8 |
| то же | 5 | `dot` (ЛЦУ) | (0.13953, 0.09362, -0.35618) | (+0.38166, +0.45527) | (-0.12732, -0.10965, -0.14382) | (+5.8e-8, +5.2e-8) | 3.8e-8 |
| `wpn_addon_world_models\wpn_scope_aimpoint_world.ogf` + `wpn_body`, `addon_item_pos`, `aim_z_rot = 0.12` | 3 | `wpn_scope_2` | (0.13993, 0.12753, -0.31882) | (+0.42762, +0.69281) | (-0.12366, -0.14336, -0.18118) | (+2.9e-8, 0) | 2.7e-8 |
| `wpn_ak74u_isg_aimpoint_hud.ogf`, повёрнутая HUD-камера (eye (1.5, -0.7, 2.25), yaw/pitch/roll 1.1/-0.35/0.22, FOV 75°, аспект 21:9), поправки, `aim_z_rot = -0.18` | 14 | `wpn_scope` | (1.30557, -0.81156, 2.03790) | (+0.18343, -0.15250) | (-0.08805, +0.05068, -0.20860) | (0, -3.1e-7) | 2.7e-7 |

Замечания по ассетам: в дереве 1265 OGF; кость с точным именем `wpn_scope` есть в 3
моделях оружия (`wpn_bas\wpn_ak74u_isg\wpn_ak74u_isg_aimpoint_hud.ogf`,
`wpn_bas\wpn_ak74_isg\wpn_ak74_isg_hud.ogf`, `wpn_9a91\wpn_9a91.ogf`); в `wpn_a545_hud.ogf`
и `wpn_abakan.ogf` строка `wpn_scope` встречается только как подстрока — точной кости нет.
В `wpn_addon_world_models\wpn_scope_*` — `wpn_scope_2` (48 моделей
прицелов) и `dot` (12 моделей, напр. `wpn_scope_bossxe_world.ogf`). Отдельных HUD-моделей
аддонов в дереве нет (аддоны в HUD вшиты в модели оружия вида `*_isg_*_hud.ogf`), поэтому
цепочка «оружие → родительская кость → аддон» проверена на реальной модели прицела с реальной
родительской костью оружия и синтетическим `addon_item_pos`. Если корень ассетов отсутствует,
тесты печатают `skip: ...` и проходят.

**Микробенч (`tests/microbench.rs`)** — счётчик аллокаций через глобальный аллокатор:
`allocations: solve=0 variants=0 cache_hit=0 blend=0 (verified)` (1000 решений полной
цепочки, все слоты × все режимы поворота, 10 000 попаданий в кэш, 10 000 шагов blend — ноль
аллокаций). Время (`--release`, 200 000 итераций, Windows, MSVC; в dev-профиле — 163 нс):

| Операция | Время |
|---|---|
| `aim_offset_to_center`, полная цепочка (родительская кость + поправки + aim-поворот, 2 расчёта цепочки) | **156.8 нс** |
| `aim_offset_to_center`, минимальная цепочка (без родительской кости/поворота/поправок) | **80.2 нс** |
| попадание в кэш (`get_or_solve`, ключ не изменился) | **6.9 нс** |
| сборка ключа `AimKey::new` | **7.5 нс** |
| выключенный путь (`AimBlend::update` + `is_active`, hip) | **4.2 нс** |

Полный расчёт при 60 fps — 0.0009 % кадра; в реальном цикле он выполняется только при смене
ключа (attach/detach, зум, кадр idle, FOV/аспект), в остальных кадрах — сравнение ключа или
один `bool`.

## 6. Ограничения

* Крейт не знает про скелет/анимации: матрицы костей ему подают снаружи (`BoneTransforms`),
  поза берётся на момент вызова; кэш опирается на ревизии вызывающего (`rig_rev`/`mount_rev`).
* Решается только **сдвиг корня** рига (как в X-Ray): масштаб модели и кинематика рук не
  трогаются; при `depth_scale != 1` глубина сходится к `target_depth` геометрически за
  несколько пересчётов (это параметр, а не ошибка).
* `rot` — линейный HPB-вектор (сумма `base_rot + correct_rot + (0, 0, aim_z_rot + roll)`),
  как в X-Ray; бленд масштабирует его покомпонентно, а не slerp-ом.
* Вращение вокруг оси прицела (`aim_z_rot`/roll) реализовано как `Rz` в rig-local, как в
  X-Ray; полноценный «roll с компенсацией по анимации рук» — задача `HudRig`.
* Реальные HUD-модели аддонов (отдельные от оружия) в текущем контенте GW отсутствуют —
  цепочка «аддон отдельной моделью» проверена на world-моделях прицелов.

## 7. Следующие шаги интеграции

1. **`HudRig`** (план 47 §3, W-2): владелец `player_hud`-аналога — хранит `ViewModelRig`,
   `ScopeMount`, `AimBlend`, `AimCache`, ревизии; считает `item_root` из анимации рук/якорей
   (`ancor_*`), отдаёт `AimOffset` в позу предмета; `AimBlend::is_active()` как гейт.
2. **`gwe-render`**: HUD-пасс оружия/рук — камера как `HudCamera` (fov/aspect из рендера),
   применение `offset`/`rot` к модели предмета; скиннинг — `gwe-anim` → `BoneTable` из
   глобальных матриц (кэшировать на кадр).
3. **`gwe-app`**: прицеливание (`aim` ввод) → `AimBlend::update(dt, aiming)`; смена
   аддона/зума → `mount_rev += 1`; загрузка HUD-профиля (`aim_hud_offset_*`,
   `aim_hud_correct_offset_*`, `need_calc_with_rot`, `aim_z_rot`, `inverted`) из конфигов
   (`gwe-items`, план 47B) в `ViewModelRig`/`ScopeMount`.
4. **`gwe-items`**: `AttachmentDef.scope`/`laser` → `ScopeMount` (имена костей, `aim_z_rot`,
   `inverted`, `addon_item_pos`), `SocketDef.bone` → `parent_bone`.
5. Диагностика: `--report-hud-aim` (лог `scope_world`, `ndc`, `offset`, `applied_ndc`,
   `status`) и юнит-тесты на реальных HUD-секциях, когда появится `HudRig`.

## 8. Почему без скрытых дублей `model_2`/`model_3` и фиксации по idle

В xray-16/форках оффсет прицела считается от зафиксированной idle-позиции оружия; чтобы
получить стабильную опорную позу, в контент добавляли скрытые дубли HUD-моделей
(`model_2`, `model_3`) — костыль. В GWE он **не нужен**:

* `aim_offset_to_center` решает задачу от **текущей** позы: на входе реальные матрицы костей
  оружия и аддона в этот кадр (цепочка `item_root → поправки/поворот → родительская кость →
  addon_item_pos → wpn_scope/wpn_scope_2/dot`), на выходе сдвиг корня в `cam_base`, при
  котором выбранная кость проецируется точно в NDC `(0, 0)` (остаток ≤1e-4).
* Скрытые дубли не загружаются и не рендерятся; опорная поза не фиксируется. При анимации
  рук/оружия матрицы костей меняются каждый кадр, и сдвиг пересчитывается от новой позы
  (кэш `AimKey` инвалидируется по ревизии позы/камеры/FOV/аспекта; на статичной позе —
  попадание в кэш за ~7 нс, вне прицеливания — 0 расчётов).
* Альтернатива «двигать камеру» отклонена: она сдвигала бы мир и прицел. Двигается только
  model-матрица HUD-слоя (`HudLayer::Weapon`) в camera-space; окружение/CSM/скиннинг — общие.
* Для совместимости с данными X-Ray сохранены режимы поворота (`need_calc_with_rot` →
  `RotationMode`) и ручной trim `dot` (`LaserTrim::XRAY_DOT`), но это не делает оффсет
  зависимым от idle-позы.
* Глубина: `target_depth=0.5`/`depth_scale=1` — паритет X-Ray; `depth_scale=0` центрирует
  только x/y без изменения масштаба. Параметр настраивается на крепление.

## 9. Кость `dot` и точка ЛЦУ: без `model_3`, с живой анимацией

У лазерных аттачей к кости `dot` прикреплён меш точки ЛЦУ. В форке xray-16 для неё делали
скрытый дубль `model_3`, чтобы точка повторяла анимации HUD, но в прицеливании оставалась в
центре. В GWE это решается тем же живым решателем, без дублей:

* **Якорь прицеливания.** `AimSlot::Laser` выбирает кость `dot` в цепочке
  `item_root → поправки/aim-поворот → родительская кость → addon_item_pos → dot`.
  `aim_offset_to_center` считает сдвиг от **текущих** матриц костей этой позы/анимации так, что
  `dot` проецируется в NDC `(0, 0)`. `LaserTrim::XRAY_DOT` (ручной `(-0.04,-0.04,0)` /
  `(0,0,-0.2)`) остаётся только опцией совместимости; по умолчанию `laser_trim = None` —
  точное центрирование, а не эвристика.
* **В hip-режиме** (`AimSlot::Laser` не активен) сдвига нет: точка ЛЦУ — часть HUD-рига и
  движется/вращается по анимации модели (idle, sway, recoil, перезарядка).
* **В прицеливании** (blend > 0) root-сдвиг компенсирует смещение кости `dot` до центра, но
  локальные матрицы кости и меша по-прежнему берутся из анимации: вращение/масштаб/деформация
  точки и всего оружия продолжают следовать HUD-анимации; положение точки при этом остаётся
  точно в центре (NDC 0,0) на каждом кадре. При смене анимации поза-ревизия инвалидирует кэш
  `AimKey`, поэтому компенсация пересчитывается от новой позы.
* **Меш точки/аддона.** Если `dot` и меш ЛЦУ лежат в отдельной модели аддона, он рендерится как
  часть того же HUD-рига (общая палитра/иерархия костей, общий root-сдвиг; при смене аддона
  геометрия пересобирается один раз и кэшируется). Скрытая полная копия HUD-модели не нужна.
* **Выбор якоря.** Оптический прицел (`wpn_scope`/`wpn_scope_2`) и `dot` — разные `AimSlot`:
  при активном прицеле центрируется кость прицела; при ЛЦУ-режиме — `dot`. Одновременно
  центрировать обе кости нельзя (если они не совпадают в модели) — выбирается активный якорь,
  для отсутствующей кости срабатывает статус-фолбэк (`MissingBone`, без паники/NaN).
* **Проверка (план):** тест на реальной цепочке `dot` с изменением позы (сдвиг/вращение кости
  в `LocalPose` → `aim_offset_to_center` центрирует `dot`, NDC ≤1e-4, hip — без сдвига),
  тест кэша/инвалидации по `pose_rev`, опционально `XRAY_DOT` как ручной trim.
