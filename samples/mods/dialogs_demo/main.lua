-- dialogs_demo — sample mod for the dialogue API (`gwe.dialogs.*`, wave 19D).
--
-- Run: gwe-headless --root D:\Games\GlobalWarRust --level factory --lua dialogs_demo
--        --lua-events 200 --ticks 120 --agents 20
--
-- On the first `sim_tick` the module walks a real GW dialogue branch and
-- queues the output lines; the following `sim_tick`s flush at most two lines
-- each (the headless runner prints at most 2 `log` commands per tick and 20
-- per run). The demo:
--   * reads the dialogue catalog (`gwe.dialogs.list/has/info`) — the database
--     is parsed from `configs/gameplay/dialogs*.xml` on the first call;
--   * checks dialog availability (`gwe.dialogs.available`) for a real dialog
--     and for an unknown id (domain errors are `nil, err`, never a panic);
--   * opens `bar_arena_man_job` (the Bar arena manager, `dialogs_bar.xml`):
--     phrase 0 "Я хочу сразиться..." with 8 fight offers, 1 available and 7
--     locked by `has_info` conditions (their reasons are listed);
--   * selects the first offer -> phrase 11 (the first fight briefing) with the
--     two replies "Я готов." / "Я не готов.";
--   * selects "Я готов." -> phrase 111, which gives the arena info portions
--     (`bar_arena_fight_1`, `bar_arena_fight`) and runs the script action
--     `dialogs.break_dialog` (the module registers an action hook for it);
--   * logs the session event log (`gwe.dialogs.info().events`) and closes.
--
-- `mod.stats()` returns the module counters.

local mod = {
    ticks = 0,
    planned = false,
    queue = {},
    flushed = 0,
    dialogs = 0,
    phrases = 0,
    load_ms = 0,
    opened = 0,
    selections = 0,
    replies_total = 0,
    replies_locked = 0,
    action_hook_calls = 0,
    info_given = false,
    finished = false,
    closed = false,
    unknown_error = false,
}

local DIALOG = "bar_arena_man_job"
-- Lines flushed per tick: the headless bridge prints at most 2 per tick.
local FLUSH_PER_TICK = 2

local function say(fmt, ...)
    mod.queue[#mod.queue + 1] = string.format(fmt, ...)
end

local function text(value)
    if value == nil then
        return "nil"
    end
    return tostring(value)
end

function mod.plan_demo()
    -- 1. Hooks: the arena dialog runs a script action when the fight starts.
    gwe.dialogs.register_action("dialogs.break_dialog", function(ctx)
        mod.action_hook_calls = mod.action_hook_calls + 1
    end)
    gwe.dialogs.register_predicate("dialogs_demo.always_false", function()
        return false
    end)

    -- 2. Catalog (the database loads on this first call).
    local ids = gwe.dialogs.list()
    local info = gwe.dialogs.info()
    mod.dialogs = info.dialogs
    mod.phrases = info.phrases
    mod.load_ms = info.load_ms
    say("%d dialog(s) id(s), %d dialogs / %d phrases in the db, load %.2f ms, %d predicate(s) + %d action(s) registered",
        #ids, mod.dialogs, mod.phrases, mod.load_ms, #info.predicates, #info.actions)
    say("has(%s)=%s has(no_such_dialog)=%s", DIALOG,
        text(gwe.dialogs.has(DIALOG)), text(gwe.dialogs.has("no_such_dialog")))

    -- 3. Availability: a real dialog passes, an unknown one reports why.
    local ok, reasons = gwe.dialogs.available(DIALOG)
    local bad, bad_reasons = gwe.dialogs.available("no_such_dialog")
    say("available(%s)=%s (reasons=%s); available(no_such_dialog)=%s reason=%s",
        DIALOG, text(ok), text(reasons and #reasons), text(bad), text(bad_reasons and bad_reasons[1]))

    -- 4. Open the arena dialog.
    local state, err = gwe.dialogs.open(DIALOG)
    if not state then
        say("open(%s) -> FAILED: %s", DIALOG, text(err))
        return
    end
    mod.opened = mod.opened + 1
    mod.replies_total = #state.replies
    say("open(%s) -> phrase '%s' '%s' (%d replies)", state.id, state.phrase,
        gwe.loc(state.text), #state.replies)
    local first = state.replies[1]
    local second = state.replies[2]
    say("  reply[%d] '%s' available=%s; reply[%d] '%s' available=%s reason=%s",
        first.index, gwe.loc(first.text), text(first.available),
        second.index, gwe.loc(second.text), text(second.available), text(second.reason))
    for _, reply in ipairs(state.replies) do
        if not reply.available then
            mod.replies_locked = mod.replies_locked + 1
        end
    end
    say("  %d of %d replies locked (has_info conditions); %d available",
        mod.replies_locked, #state.replies, #state.replies - mod.replies_locked)

    -- 5. Locked reply: `nil, err`, the state stays on phrase 0.
    local bad_select, bad_err = gwe.dialogs.select(second.index)
    say("select(locked index %d) -> %s, err='%s'; still phrase '%s'",
        second.index, text(bad_select), text(bad_err), gwe.dialogs.current().phrase)

    -- 6. Take the first offer: phrase 11 with "Я готов." / "Я не готов.".
    local step = assert(gwe.dialogs.select(first.index))
    mod.selections = mod.selections + 1
    local after = gwe.dialogs.current()
    say("select(%d) -> phrase '%s' '%s' finished=%s (%d replies)",
        step.index, step.phrase, gwe.loc(step.text), text(step.finished), #after.replies)
    say("  replies: [%d] '%s' available=%s, [%d] '%s' available=%s",
        after.replies[1].index, gwe.loc(after.replies[1].text), text(after.replies[1].available),
        after.replies[2].index, gwe.loc(after.replies[2].text), text(after.replies[2].available))

    -- 7. Say "Я готов." -> phrase 111: info portions + the break_dialog action.
    local last = assert(gwe.dialogs.select(after.replies[1].index))
    mod.selections = mod.selections + 1
    mod.finished = last.finished == true
    mod.info_given = gwe.dialogs.has_info("bar_arena_fight_1") and gwe.dialogs.has_info("bar_arena_fight")
    say("select(%d) -> phrase '%s' '%s' finished=%s reason=%s",
        last.index, last.phrase, gwe.loc(last.text), text(last.finished), text(last.finish_reason))
    say("  infos given: bar_arena_fight_1=%s bar_arena_fight=%s; action hook calls=%d",
        text(gwe.dialogs.has_info("bar_arena_fight_1")),
        text(gwe.dialogs.has_info("bar_arena_fight")), mod.action_hook_calls)

    -- 8. Session event log.
    local done = gwe.dialogs.info()
    say("  session events: %d (%s)", #done.events, table.concat(done.events, " | "))
    say("  info: dialog=%s phrase=%s steps=%d finished=%s reason=%s infos=%s",
        text(done.dialog), text(done.phrase), done.steps, text(done.finished),
        text(done.finish_reason), table.concat(done.infos, ","))

    -- 9. Closed again.
    mod.closed = gwe.dialogs.close()
    say("close() -> %s; current()==nil: %s", text(mod.closed), text(gwe.dialogs.current() == nil))
    say("summary: dialogs=%d phrases=%d load=%.2f ms opened=%d selections=%d replies=%d locked=%d finished=%s infos=%s action_hooks=%d closed=%s",
        mod.dialogs, mod.phrases, mod.load_ms, mod.opened, mod.selections, mod.replies_total,
        mod.replies_locked, text(mod.finished), text(mod.info_given), mod.action_hook_calls,
        text(mod.closed))
end

local function flush()
    for _ = 1, FLUSH_PER_TICK do
        local line = mod.queue[1]
        if not line then
            return
        end
        table.remove(mod.queue, 1)
        if gwe.command("log", "dialogs_demo: " .. line) then
            mod.flushed = mod.flushed + 1
        end
    end
end

function mod.on_load()
    -- The queued lines are flushed on a repeating host timer: the headless
    -- bridge prints at most 2 `log` commands per tick.
    gwe.on("timer", function(ev)
        if ev.text == "dialogs_demo_flush" then
            flush()
        end
    end)
    gwe.on("sim_tick", function()
        mod.ticks = mod.ticks + 1
        if not mod.planned then
            mod.planned = true
            mod.plan_demo()
            gwe.command("set_timer", "dialogs_demo_flush", 0.05, true)
        end
    end)
end
function mod.on_unload()
    mod.unloaded = true
end

function mod.stats()
    return {
        ticks = mod.ticks,
        dialogs = mod.dialogs,
        phrases = mod.phrases,
        load_ms = mod.load_ms,
        opened = mod.opened,
        selections = mod.selections,
        replies_total = mod.replies_total,
        replies_locked = mod.replies_locked,
        action_hook_calls = mod.action_hook_calls,
        info_given = mod.info_given,
        finished = mod.finished,
        closed = mod.closed,
        queued = #mod.queue,
        flushed = mod.flushed,
    }
end

return mod
