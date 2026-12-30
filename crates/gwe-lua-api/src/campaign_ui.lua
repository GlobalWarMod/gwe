-- Numeric UI event codes from xrUICore/UIMessages.h.
ui_events = {
    WINDOW_LBUTTON_DOWN = 0,
    WINDOW_RBUTTON_DOWN = 1,
    WINDOW_CBUTTON_DOWN = 2,
    WINDOW_LBUTTON_UP = 3,
    WINDOW_RBUTTON_UP = 4,
    WINDOW_CBUTTON_UP = 5,
    WINDOW_MOUSE_MOVE = 6,
    WINDOW_MOUSE_WHEEL_UP = 7,
    WINDOW_MOUSE_WHEEL_DOWN = 8,
    WINDOW_MOUSE_WHEEL_LEFT = 9,
    WINDOW_MOUSE_WHEEL_RIGHT = 10,
    WINDOW_LBUTTON_DB_CLICK = 11,
    WINDOW_KEY_PRESSED = 12,
    WINDOW_KEY_RELEASED = 13,
    WINDOW_KEY_HOLD = 14,
    WINDOW_MOUSE_CAPTURE_LOST = 15,
    WINDOW_KEYBOARD_CAPTURE_LOST = 16,
    WINDOW_FOCUS_RECEIVED = 17,
    WINDOW_FOCUS_LOST = 18,
    BUTTON_CLICKED = 19,
    BUTTON_DOWN = 20,
    TAB_CHANGED = 21,
    CHECK_BUTTON_SET = 22,
    CHECK_BUTTON_RESET = 23,
    RADIOBUTTON_SET = 24,
    DRAG_DROP_ITEM_DRAG = 25,
    DRAG_DROP_ITEM_DROP = 26,
    DRAG_DROP_ITEM_DB_CLICK = 27,
    DRAG_DROP_ITEM_LBUTTON_CLICK = 28,
    DRAG_DROP_ITEM_RBUTTON_CLICK = 29,
    DRAG_DROP_ITEM_SELECTED = 30,
    DRAG_DROP_ITEM_FOCUSED_UPDATE = 31,
    SCROLLBOX_MOVE = 32,
    SCROLLBAR_VSCROLL = 33,
    SCROLLBAR_HSCROLL = 34,
    SCROLLBAR_NEEDUPDATE = 35,
    CHILD_CHANGED_SIZE = 36,
    LIST_ITEM_CLICKED = 37,
    LIST_ITEM_SELECT = 38,
    LIST_ITEM_UNSELECT = 39,
    LIST_ITEM_FOCUS_RECEIVED = 40,
    PROPERTY_CLICKED = 41,
    MESSAGE_BOX_OK_CLICKED = 42,
    MESSAGE_BOX_YES_CLICKED = 43,
    MESSAGE_BOX_QUIT_WIN_CLICKED = 44,
    MESSAGE_BOX_QUIT_GAME_CLICKED = 45,
    MESSAGE_BOX_NO_CLICKED = 46,
    MESSAGE_BOX_CANCEL_CLICKED = 47,
    MESSAGE_BOX_COPY_CLICKED = 48,
    TALK_DIALOG_TRADE_BUTTON_CLICKED = 49,
    TALK_DIALOG_UPGRADE_BUTTON_CLICKED = 50,
    TALK_DIALOG_QUESTION_CLICKED = 51,
    PDA_TASK_SET_TARGET_MAP = 52,
    PDA_TASK_SHOW_MAP_SPOT = 53,
    PDA_TASK_HIDE_MAP_SPOT = 54,
    PDA_TASK_SHOW_HINT = 55,
    PDA_TASK_HIDE_HINT = 56,
    PDA_TASK_RELOAD_FILTERS = 57,
    INVENTORY_DROP_ACTION = 58,
    INVENTORY_EAT_ACTION = 59,
    INVENTORY_EAT2_ACTION = 60,
    INVENTORY_EAT3_ACTION = 61,
    INVENTORY_EAT4_ACTION = 62,
    INVENTORY_EAT5_ACTION = 63,
    INVENTORY_DONATE_ACTION = 64,
    INVENTORY_PLAY_ACTION = 65,
    INVENTORY_TO_BELT_ACTION = 66,
    INVENTORY_TO_SLOT_ACTION = 67,
    INVENTORY_TO_BAG_ACTION = 68,
    INVENTORY_ATTACH_ADDON = 69,
    INVENTORY_REPAIR = 70,
    INVENTORY_ATTACH_WEAPON_ADDON = 71,
    INVENTORY_DETACH_WEAPON_ADDON = 72,
    INVENTORY_ATTACH_SCOPE_ADDON = 73,
    INVENTORY_DETACH_SCOPE_ADDON = 74,
    INVENTORY_ATTACH_SILENCER_ADDON = 75,
    INVENTORY_DETACH_SILENCER_ADDON = 76,
    INVENTORY_ATTACH_GRENADE_LAUNCHER_ADDON = 77,
    INVENTORY_DETACH_GRENADE_LAUNCHER_ADDON = 78,
    INVENTORY_RELOAD_MAGAZINE = 79,
    INVENTORY_UNLOAD_MAGAZINE = 80,
    INVENTORY_SELL_ALL_ITEMS = 81,
    INVENTORY_SELL_ITEM = 82,
    EDIT_TEXT_COMMIT = 83,
    EDIT_TEXT_CANCEL = 84,
    MAP_SHOW_HINT = 85,
    MAP_HIDE_HINT = 86,
    MAP_SELECT_SPOT = 87,
    MAP_SELECT_SPOT2 = 88,
    MAIN_MENU_RELOADED = 89,
    MAP_CHANGE_SPOT_HINT_ACT = 90,
    MAP_REMOVE_SPOT_ACT = 91,
}

local tokens, translate = {}, game.translate_string
function game.register_string_token(key, value)
    assert(type(key) == "string" and type(value) == "string")
    tokens[key] = value
end
function game.unregister_string_token(key) tokens[key] = nil end
function game.translate_string(key)
    local text = translate(key)
    if not next(tokens) or text == key or type(text) ~= "string" then return text end
    return (text:gsub("@([^@]+)@", function(name)
        if tokens[name] ~= nil then return tokens[name] end
        local value = translate(name)
        if value ~= name then return value end
    end))
end
setmetatable(axr_main, {__index = function(t, key)
    if key == "config" and rawget(_G, "ini_file_ex") then
        local cfg = ini_file_ex("axr_options.ltx", true)
        rawset(t, key, cfg)
        return cfg
    end
end})
