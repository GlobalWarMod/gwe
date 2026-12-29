use super::SlotView;
use gwe_ui_xray::StringTable;

/// Engine-specific terms missing from the original string tables. English
/// host messages remain unchanged in console output and diagnostics.
fn term<'a>(lang: &str, key: &'a str) -> &'a str {
    let labels = match key {
        "Level" => ["Локация", "Gebiet", "Lokacja"],
        "Tick" => ["Тик", "Tick", "Krok"],
        "Time" => ["Время", "Spielzeit", "Czas gry"],
        "Engine" => ["Движок", "Engine", "Silnik"],
        "File" => ["Файл", "Datei", "Plik"],
        "Backup" => ["Резервная копия", "Sicherung", "Kopia zapasowa"],
        "Invalid save" => [
            "Повреждённое сохранение",
            "Ungültiger Spielstand",
            "Uszkodzony zapis",
        ],
        "Saving" => ["Сохранение", "Speichervorgang", "Zapisywanie"],
        "Slots" => ["Сохранения", "Spielstände", "Zapisy"],
        "Error" => ["Ошибка", "Fehler", "Błąd"],
        "Legacy import" => [
            "Импорт общего сохранения",
            "Import eines alten Spielstands",
            "Import starego zapisu",
        ],
        "Weather" => ["Погода", "Wetter", "Pogoda"],
        "Money" => ["Деньги", "Geld", "Pieniądze"],
        "Ammo" => ["Патроны", "Munition", "Amunicja"],
        "Inventory" => ["Инвентарь", "Inventar", "Ekwipunek"],
        "Loading slot" => ["Загрузка", "Laden", "Wczytywanie"],
        "Loaded slot" => ["Загружено", "Geladen", "Wczytano"],
        "Saving slot" => ["Сохранение", "Speichern", "Zapisywanie"],
        "Saved slot" => ["Сохранено", "Gespeichert", "Zapisano"],
        "Deleting slot" => ["Удаление", "Löschen", "Usuwanie"],
        "Deleted slot" => ["Удалено", "Gelöscht", "Usunięto"],
        "Save failed" => [
            "Не удалось сохранить",
            "Speichern fehlgeschlagen",
            "Nie udało się zapisać",
        ],
        "Load failed" => [
            "Не удалось загрузить",
            "Laden fehlgeschlagen",
            "Nie udało się wczytać",
        ],
        "Delete failed" => [
            "Не удалось удалить",
            "Löschen fehlgeschlagen",
            "Nie udało się usunąć",
        ],
        "Load cancelled" => [
            "Загрузка отменена",
            "Laden abgebrochen",
            "Anulowano wczytywanie",
        ],
        "Create a save first" => [
            "Сначала создайте сохранение",
            "Zuerst speichern",
            "Najpierw zapisz grę",
        ],
        _ => return key,
    };
    match lang {
        "rus" => labels[0],
        "ger" | "deu" => labels[1],
        "pol" => labels[2],
        _ => key,
    }
}

pub(super) fn status(strings: Option<&StringTable>, message: String) -> String {
    let Some(table) = strings else { return message };
    let lang = &table.language;
    for key in [
        "Loading slot",
        "Loaded slot",
        "Saving slot",
        "Saved slot",
        "Deleting slot",
        "Deleted slot",
        "Save failed",
        "Load failed",
        "Delete failed",
        "Load cancelled",
    ] {
        if let Some(tail) = message.strip_prefix(key) {
            if term(lang, key) != key {
                let detail = tail.strip_suffix(" (Esc to cancel)").unwrap_or(tail);
                let esc = if detail.len() != tail.len() {
                    " [Esc]"
                } else {
                    ""
                };
                return format!("{}{detail}{esc}", term(lang, key));
            }
        }
    }
    message
}

pub(super) fn text<'a>(table: Option<&StringTable>, key: &'a str) -> &'a str {
    table.map_or(key, |t| term(&t.language, key))
}

pub(super) fn row(table: Option<&StringTable>, view: &SlotView) -> (String, String) {
    let t = |key| text(table, key);
    if t("Level") == "Level" {
        return (super::slot_row_label(view), super::slot_detail_text(view));
    }
    let i = &view.info;
    let mut label = i.slot.clone();
    if i.source == gwe_save::SlotSource::Legacy {
        label = format!("[legacy] {label}");
    }
    let mut detail = label.clone();
    if let Some(m) = &i.metadata {
        let when = if m.saved_at_ms == 0 {
            "—".into()
        } else {
            crate::save_app::format_saved_at(m.saved_at_ms)
        };
        let level = table.and_then(|s| s.resolve(&m.level)).unwrap_or(&m.level);
        label.push_str(&format!(" | {level} | {} {} | {when}", t("Tick"), m.tick));
        detail.push_str(&format!(
            " — {} B — {} {} | {when}\n{} {level} | {} {} | {} {:.1} s ({:.3} h)\n{:02x?}",
            i.size,
            t("Engine"),
            m.engine_version,
            t("Level"),
            t("Tick"),
            m.tick,
            t("Time"),
            m.game_time_ms as f64 / 1000.,
            m.hours,
            m.fingerprint
        ));
        if let Some(p) = &view.preview {
            if p.has_actor {
                detail.push_str(&format!(
                    "\nHP {:.0}/{:.0} | {} {}/{} | {} {}",
                    p.hp,
                    p.max_hp,
                    t("Ammo"),
                    p.ammo,
                    p.max_ammo,
                    t("Money"),
                    p.money
                ));
            }
            detail.push_str(&format!(
                "\n{} {}/{} | NPC {} | {} {}",
                t("Inventory"),
                p.inventory_stacks,
                p.inventory_items,
                p.sim_agents,
                t("Weather"),
                p.weather
            ));
            if p.has_player {
                detail.push_str(&format!(
                    " | XYZ {:.1?} {:.0}° {:.0}°",
                    p.player_pos,
                    p.player_yaw.to_degrees(),
                    p.player_pitch.to_degrees()
                ));
            }
            detail.push_str(&format!(" | {}/{}", p.picked_up, p.world_items));
        }
    } else if !view.pending {
        label.push_str(&format!(" | {}", t("Invalid save")));
        if let Some(tick) = view.recovery_tick {
            label.push_str(&format!(" | {} {tick}", t("Backup")));
        }
        detail = format!(
            "{label}\n{}\n{} — {}",
            i.error.as_deref().unwrap_or(""),
            t("File"),
            i.path.display()
        );
    }
    if view.pending {
        label.push_str(&format!(" | {}…", t("Saving")));
        detail.push_str(&format!("\n{}…", t("Saving")));
    }
    if i.source == gwe_save::SlotSource::Legacy {
        detail.push_str(&format!("\n{} — {}", t("Legacy import"), i.path.display()));
    }
    (label, detail)
}
