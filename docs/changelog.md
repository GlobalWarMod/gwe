# Changelog GWE (движок)

Перенесено из gw-site (вики мода на xray-16); далее ведётся только здесь.

2026-12-26 — В GWE (GlobalWar Engine) добавлены Lua-модули [торговли](../lua_api/#gwetrade--торговля) (`gwe.trade.*`: торговцы из конфигов, цены, покупка и продажа, лимит веса, `register_trader`), [экипировки и апгрейдов](../lua_api/#экипировка-апгрейды-и-статы-gweactor) (`gwe.actor.equip`, `unequip`, `equipped`, `equipment_stats`, `apply_upgrade`, `upgrades`, `available_upgrades`; `gwe.actor.state()` теперь отдаёт броню, защиту, вес и надетое) и [диалогов X-Ray](../lua_api/#gwedialogs--диалоги-x-ray) (`gwe.dialogs.*`: каталог из 841 диалога, сессия диалога, info-флаги, предикаты и действия на Lua). В приложении появились HUD и панель инвентаря (`--ui-hud`, `--hud-inventory`) и окно диалога (`--dialog <id>`, `--dialog-profile <id>`).

2026-12-25 — В GWE (GlobalWar Engine) добавлены Lua-модули [классов X-Ray и фабрики объектов](../lua_api/#gweclasses--классы-x-ray-cse_-и-se_) (`gwe.classes.*`, `cse_*`, `class`/`super`), [схем поведения NPC и селекторов](../lua_api/#gwelogic-gweai--схемы-поведения-и-селекторы) (`gwe.logic`, `gwe.ai`) и [офлайн-мира ALife](../lua_api/#gwealife--отряды-террейны-и-офлайн-джобы) (`gwe.alife.*`), а также [именованные события движка](../lua_api/#именованные-события-движка) (`hit`, `actor_damaged`, `death`, `hear`, `squad_alert`, `trade_started`, `scheme_switched`) в `gwe.events`.

2026-12-24 — В GWE (GlobalWar Engine) добавлены Lua-модули [действий и привязок](../lua_api/#gweinput--действия-и-привязки) (`gwe.input.*`) и [предметов, инвентаря, состояния игрока и событий](../lua_api/#gweitems-gweinventory-gweactor-gweevents--предметы-инвентарь-состояние-игрока-и-события) (`gwe.items`, `gwe.inventory`, `gwe.actor`, `gwe.events`).
