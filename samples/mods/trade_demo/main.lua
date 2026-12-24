-- trade_demo — sample mod for the trade API (`gwe.trade.*`, wave 19A).
--
-- Run: gwe-headless --root D:\Games\GlobalWarRust --level factory --lua trade_demo
--        --lua-events 200 --ticks 600 --agents 20
--
-- On the first `sim_tick` the module plans its demo and queues the output
-- lines; the following `sim_tick`s flush at most two lines each (the headless
-- runner prints at most 2 `log` commands per tick and 20 per run). The demo:
--   * lists the traders loaded from `configs/misc/trade/**` (`gwe.trade.list_traders`)
--     and prints the assortment of `trade_barman` (`gwe.trade.trader`);
--   * quotes bread with and without a count (`gwe.trade.price`);
--   * registers a synthetic trader (`gwe.trade.register_trader`) and runs
--     buys / sells:
--       - a valid buy and a valid sell (receipt: unit price, total, wallet,
--         stock, weight);
--       - out of stock, item not traded, unknown trader, not enough items,
--         carry limit exceeded (`gwe.trade.set_max_weight`) and a zero count
--         (argument error raised by the Lua wrapper, caught with `pcall`);
--   * logs the wallet and the `money_changed` events dispatched by the trades.
--
-- `mod.stats()` returns the module counters.

local mod = {
    ticks = 0,
    planned = false,
    queue = {},
    flushed = 0,
    traders = 0,
    goods = 0,
    items_known = false,
    buys_ok = 0,
    buys_failed = 0,
    sells_ok = 0,
    sells_failed = 0,
    arg_errors = 0,
    money_events = 0,
    money = 0,
}

local DEMO_TRADER = "trade_demo_shop"
-- Lines flushed per tick: the headless bridge prints at most 2 per tick.
local FLUSH_PER_TICK = 2

local function say(fmt, ...)
    mod.queue[#mod.queue + 1] = string.format(fmt, ...)
end

local function show_trader(id)
    local trader = gwe.trade.trader(id)
    if not trader then
        say("trader '%s' not found", id)
        return
    end
    say("trader %s: %d goods, %d stock entries, condition_factor=%.2f discount=%s (buy=%.2f sell=%.2f)",
        trader.id, #trader.goods, #trader.stock, trader.condition_factor,
        tostring(trader.discount_section), trader.discount_buy, trader.discount_sell)
    local good = trader.goods[1]
    if good then
        say("  %s x%d (probability %.2f) buy=%s sell=%s stock=%d",
            good.section, good.count, good.probability,
            tostring(good.price), tostring(good.sell_price), good.stock)
    end
end

local function quote(id, item, count, side)
    local price, err = gwe.trade.price(id, item, count, side)
    if not price then
        say("price(%s, %s, %s, %s) -> FAILED: %s", id, item, tostring(count), tostring(side), err)
        return
    end
    say("price(%s, %s) side=%s x%d: unit=%d total=%d",
        id, item, price.side, price.count, price.unit, price.total)
end

local function buy(id, item, count)
    local receipt, err = gwe.trade.buy(id, item, count)
    if receipt then
        mod.buys_ok = mod.buys_ok + 1
        say("buy(%s, %s, %d) -> unit=%d total=%d money=%d stock=%d weight=%.2f",
            id, item, count, receipt.unit_price, receipt.total, receipt.money,
            receipt.stock, receipt.weight)
        return receipt
    end
    mod.buys_failed = mod.buys_failed + 1
    say("buy(%s, %s, %d) -> FAILED: %s", id, item, count, tostring(err))
    return nil
end

local function sell(id, item, count)
    local receipt, err = gwe.trade.sell(id, item, count)
    if receipt then
        mod.sells_ok = mod.sells_ok + 1
        say("sell(%s, %s, %d) -> unit=%d total=%d money=%d stock=%d",
            id, item, count, receipt.unit_price, receipt.total, receipt.money, receipt.stock)
        return receipt
    end
    mod.sells_failed = mod.sells_failed + 1
    say("sell(%s, %s, %d) -> FAILED: %s", id, item, count, tostring(err))
    return nil
end

function mod.plan_demo()
    -- 1. Traders from the configs.
    local traders = gwe.trade.list_traders()
    mod.traders = #traders
    say("%d trader(s) available, first=%s last=%s",
        #traders, tostring(traders[1] or "-"), tostring(traders[#traders] or "-"))
    show_trader("trade_barman")

    -- 2. Prices of a real trader.
    quote("trade_barman", "bread")
    quote("trade_barman", "bread", 3)
    quote("trade_barman", "bread", 1, "sell")

    -- 3. A synthetic trader with a small assortment.
    local registered, reg_err = gwe.trade.register_trader({
        id = DEMO_TRADER,
        buy = { bread = 0.5, medkit = 0.5 },
        sell = { bread = 1.0, medkit = 1.0 },
        goods = { bread = 5, medkit = 2 },
        condition_factor = 0.3,
        discount_buy = 1.0,
        discount_sell = 0.9,
    })
    if not registered then
        say("register_trader failed: %s", tostring(reg_err))
        return
    end
    mod.traders = mod.traders + 1
    local shop = gwe.trade.trader(DEMO_TRADER)
    mod.goods = shop and #shop.goods or 0
    say("registered %s: %d goods, stock bread=%d medkit=%d",
        DEMO_TRADER, mod.goods, gwe.trade.stock(DEMO_TRADER, "bread"),
        gwe.trade.stock(DEMO_TRADER, "medkit"))

    -- Wallet for the demo purchases.
    gwe.inventory.set_money(1000)
    mod.money = gwe.inventory.money()
    mod.items_known = #gwe.items.list() > 0
    say("wallet=%d, carry limit=%.1f kg, items known=%s",
        mod.money, gwe.trade.max_weight(), tostring(mod.items_known))

    -- 4. Valid buy / sell.
    buy(DEMO_TRADER, "bread", 2)
    sell(DEMO_TRADER, "bread", 1)

    -- 5. Failing paths: a failure never changes the wallet or the stock.
    buy(DEMO_TRADER, "bread", 99)        -- out of stock
    buy(DEMO_TRADER, "wpn_pm_bas", 1)    -- not sold by this trader
    buy("no_such_trader", "bread", 1)    -- unknown trader
    sell(DEMO_TRADER, "medkit", 5)       -- not enough items
    say("carry limit -> %.1f kg", gwe.trade.set_max_weight(0.1))
    buy(DEMO_TRADER, "bread", 1)         -- too heavy
    gwe.trade.set_max_weight(50)
    -- Argument errors are raised by the Lua wrapper (`error(...)`).
    local ok, call_err = pcall(gwe.trade.buy, DEMO_TRADER, "bread", 0)
    mod.arg_errors = mod.arg_errors + 1
    say("buy(count=0) -> %s", ok and "unexpected success" or ("error: " .. tostring(call_err)))

    -- 6. Summary.
    mod.money = gwe.inventory.money()
    say("summary: traders=%d buys ok/fail=%d/%d sells ok/fail=%d/%d money=%d money_events=%d bread=%d",
        mod.traders, mod.buys_ok, mod.buys_failed, mod.sells_ok, mod.sells_failed,
        mod.money, mod.money_events, gwe.inventory.count("bread"))
end

local function flush()
    for _ = 1, FLUSH_PER_TICK do
        local line = mod.queue[1]
        if not line then
            return
        end
        table.remove(mod.queue, 1)
        if gwe.command("log", "trade_demo: " .. line) then
            mod.flushed = mod.flushed + 1
        end
    end
end

function mod.on_load()
    gwe.events.on("money_changed", function(payload)
        mod.money_events = mod.money_events + 1
        mod.money = payload.money
    end)

    gwe.on("sim_tick", function(ev)
        mod.ticks = mod.ticks + 1
        if not mod.planned then
            mod.planned = true
            mod.plan_demo()
        else
            flush()
        end
    end)
end

function mod.on_unload()
    mod.unloaded = true
end

function mod.stats()
    return {
        ticks = mod.ticks,
        traders = mod.traders,
        goods = mod.goods,
        items_known = mod.items_known,
        buys_ok = mod.buys_ok,
        buys_failed = mod.buys_failed,
        sells_ok = mod.sells_ok,
        sells_failed = mod.sells_failed,
        arg_errors = mod.arg_errors,
        money_events = mod.money_events,
        money = mod.money,
        queued = #mod.queue,
        flushed = mod.flushed,
    }
end

return mod