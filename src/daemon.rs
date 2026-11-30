//! Демон: бесконечный цикл по всем зарегистрированным проектам.
//!
//! Каждую итерацию реестр и глобальный конфиг перечитываются с диска, поэтому
//! `autopilot add/remove/pause/resume/priority` (и Telegram-бот) действуют на
//! работающий демон без рестарта. Проекты обходятся по убыванию приоритета;
//! первая найденная задача запускает сессию, после чего обход начинается заново
//! (высокоприоритетный проект всегда получает следующую сессию первым).
//!
//! Опрос трекеров частый (`daemon.no_task_sleep`, по умолчанию 60 с), чтобы новая
//! задача бралась в работу в течение минуты. Чтобы частый опрос не шумел:
//! - разобранный `Settings` каждого проекта кэшируется до изменения его
//!   `autopilot.yaml` (для gleb_tasks разбор — это сетевой запрос резолва id);
//! - «задач нет» пишется в лог один раз при переходе в простой, а не на каждом круге;
//! - повторяющаяся ошибка конфига проекта логируется один раз, пока не изменится.
//!
//! Ошибка сессии (AUTOPILOT-4) ставит на паузу только свой проект — см. `backoff`:
//! обход идёт дальше по приоритетам, пауза растёт с каждой ошибкой подряд, после
//! `daemon.error_notify_after` ошибок оператор получает сообщение в Telegram, а
//! `status.json` показывает все такие паузы. Любое изменение реестра
//! (`autopilot resume <имя>`, кнопка в Telegram) снимает паузы досрочно.

use crate::backoff::{ErrorBook, Policy};
use crate::logger::{self, log};
use crate::registry::{
    daemon_pid, global_dir, projects_file, stop_file, DaemonStatus, GlobalConfig, ProjectEntry,
    Registry,
};
use crate::runner::{self, Outcome};
use crate::{telegram, Client, Settings, Task};
use chrono::Local;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

/// Кэш разобранных конфигов проектов: ключ — каталог `autopilot/`, значение —
/// mtime его `autopilot.yaml` на момент разбора и сам `Settings`. Перечитывается,
/// как только файл изменился, так что правки конфига подхватываются без рестарта.
#[derive(Default)]
struct SettingsCache {
    entries: HashMap<PathBuf, (Option<SystemTime>, Settings)>,
    /// Последняя залогированная ошибка конфига по проекту — чтобы не повторять её
    /// каждую минуту.
    last_errors: HashMap<String, String>,
}

impl SettingsCache {
    fn mtime(dir: &Path) -> Option<SystemTime> {
        mtime_of(&dir.join("autopilot.yaml"))
    }

    /// `Settings` проекта из кэша или заново; при ошибке — None (ошибка уже залогирована).
    fn get(&mut self, project: &crate::registry::ProjectEntry) -> Option<Settings> {
        let dir = project.autopilot_dir();
        let mtime = Self::mtime(&dir);
        if let Some((cached_mtime, settings)) = self.entries.get(&dir) {
            if *cached_mtime == mtime {
                return Some(settings.clone());
            }
        }
        match Settings::load_from(&dir) {
            Ok(s) => {
                self.entries.insert(dir, (mtime, s.clone()));
                if self.last_errors.remove(&project.name).is_some() {
                    log(&format!("[{}] конфиг снова загружается.", project.name));
                }
                Some(s)
            }
            Err(e) => {
                self.entries.remove(&dir);
                let msg = e.to_string();
                if self.last_errors.get(&project.name) != Some(&msg) {
                    log(&format!("[{}] конфиг не загружен: {msg}", project.name));
                    self.last_errors.insert(project.name.clone(), msg);
                }
                None
            }
        }
    }
}

/// Текстовый статус для CLI и Telegram.
pub fn status_text() -> String {
    let reg = Registry::load().unwrap_or_default();
    let st = DaemonStatus::read();
    let mut out = String::new();

    match daemon_pid() {
        Some(pid) => out.push_str(&format!("Демон: РАБОТАЕТ (pid {pid})\n")),
        None => out.push_str("Демон: остановлен\n"),
    }

    if daemon_pid().is_some() {
        match st.state.as_str() {
            "session" => out.push_str(&format!(
                "Сейчас: сессия «{}» [{}] (модель {}, с {})\n",
                st.task_name.as_deref().unwrap_or("?"),
                st.project.as_deref().unwrap_or("?"),
                st.model.as_deref().unwrap_or("?"),
                st.updated_at
            )),
            "limit_sleep" => out.push_str(&format!("Сейчас: пауза из-за лимита (с {})\n", st.updated_at)),
            "idle" if st.problems.is_empty() => {
                out.push_str(&format!("Сейчас: простой, задач нет (проверка {})\n", st.updated_at))
            }
            "idle" => out.push_str(&format!(
                "Сейчас: жду — проектов на паузе после ошибок: {}, в остальных задач нет (проверка {})\n",
                st.problems.len(),
                st.updated_at
            )),
            "error" => out.push_str(&format!(
                "Сейчас: ошибка сессии «{}» [{}] ({}): {}\n",
                st.task_name.as_deref().unwrap_or("?"),
                st.project.as_deref().unwrap_or("?"),
                st.updated_at,
                st.error.as_deref().unwrap_or("?")
            )),
            _ => {}
        }
        if !st.problems.is_empty() {
            out.push_str("\n⚠️ Паузы после ошибок:\n");
            for p in &st.problems {
                out.push_str(&format!(
                    "  {} — ошибок подряд: {} (с {}), задача «{}»\n      {}\n      следующая попытка: {} (раньше: autopilot resume {})\n",
                    p.project, p.failures, p.since, p.task_name, p.error, p.retry_at, p.project
                ));
            }
        }
    }

    out.push_str("\nПроекты:\n");
    if reg.projects.is_empty() {
        out.push_str("  (нет — добавь: autopilot add <dir>)\n");
    }
    for p in reg.sorted_all() {
        let state = if p.paused { "⏸ пауза" } else { "▶️ активен" };
        out.push_str(&format!("  {} — {} (приоритет {})\n", p.name, state, p.priority));
        out.push_str(&format!("      {}\n", p.dir.display()));
    }
    out
}

/// Тело демона (вызывается скрытой командой `autopilot __daemon`).
pub fn run() {
    if let Err(e) = std::fs::create_dir_all(global_dir()) {
        log(&format!("Не удалось создать {}: {e}", global_dir().display()));
    }
    let _ = std::fs::remove_file(stop_file());
    if let Err(e) = std::fs::write(crate::registry::pid_file(), std::process::id().to_string()) {
        // Без pid-файла `autopilot status/stop` не увидят демон — об этом надо знать.
        log(&format!("Не удалось записать {}: {e}", crate::registry::pid_file().display()));
    }

    log(&format!("Автопилот-демон запущен (pid {}).", std::process::id()));

    // Не даём Mac уснуть, пока жив демон.
    let caffeinate = Command::new("caffeinate")
        .args(["-dimsu", "-w", &std::process::id().to_string()])
        .spawn()
        .ok();
    if caffeinate.is_none() {
        log("caffeinate не найден — Mac может уснуть во время работы автопилота.");
    }

    // Telegram-бот (если настроен токен) — отдельный поток, живёт с процессом.
    match GlobalConfig::load() {
        Ok(cfg) => {
            if telegram::spawn(cfg.telegram.clone()).is_some() {
                log("Telegram-бот запущен.");
            } else {
                log("Telegram-бот не настроен (нет токена) — пропускаю.");
            }
        }
        Err(e) => log(&format!("config.yaml не читается: {e}")),
    }

    // При лимите на модели задачи переключаемся на fallback; сбрасывается после
    // успешной/ошибочной сессии.
    let mut model_override: Option<String> = None;
    let mut settings_cache = SettingsCache::default();
    // true, пока демон в простое: «задач нет» логируется один раз на вход в простой.
    let mut idle_logged = false;
    // Паузы проектов после ошибок сессий.
    let mut errors = ErrorBook::default();
    let mut registry_mtime = mtime_of(&projects_file());

    'outer: loop {
        if runner::stop_requested() {
            break;
        }

        let gcfg = load_global_config();
        logger::set_limits(gcfg.daemon.log_max_mb, gcfg.daemon.log_keep);
        let reg = match Registry::load() {
            Ok(r) => r,
            Err(e) => {
                logger::changed("projects.yaml", &format!("projects.yaml не читается: {e}"));
                if runner::sleep_checking_stop(60) {
                    break;
                }
                continue;
            }
        };
        logger::cleared("projects.yaml", "projects.yaml снова читается.");

        // Оператор тронул реестр (resume/pause/priority/add из CLI или Telegram) —
        // значит, смотрит на автопилот: пробуем упавшие проекты сразу.
        let mtime = mtime_of(&projects_file());
        if mtime != registry_mtime {
            registry_mtime = mtime;
            if errors.retry_now(Local::now()) {
                log("Реестр проектов изменён — паузы после ошибок сняты, пробую снова.");
            }
        }
        let active = reg.sorted_active();
        let names: Vec<&str> = active.iter().map(|p| p.name.as_str()).collect();
        errors.retain(&names);
        DaemonStatus::set_problems(errors.problems());

        let mut ran_session = false;
        for project in active {
            if runner::stop_requested() {
                break 'outer;
            }
            // Проект на паузе после ошибки — идём дальше по приоритетам.
            if errors.paused(&project.name, Local::now()) {
                continue;
            }
            let Some(settings) = settings_cache.get(project) else {
                continue;
            };
            logger::add_secret(&settings.token);
            let client = Client::new(settings);
            let Some((task, placement)) = runner::select_task(&client, project) else {
                // Пауза истекла, а запускать нечего (задачу забрали или закрыли) — серия окончена.
                if errors.clear(&project.name).is_some() {
                    log(&format!("[{}] Задач больше нет — серия ошибок снята.", project.name));
                    DaemonStatus::set_problems(errors.problems());
                }
                continue;
            };

            let outcome = runner::run_session(
                project,
                &client,
                &gcfg,
                &task,
                &placement,
                model_override.as_deref(),
            );
            ran_session = true;
            idle_logged = false;
            match outcome {
                Outcome::Stopped => break 'outer,
                Outcome::Limit => {
                    if model_override.as_deref() != Some(gcfg.daemon.fallback_model.as_str()) {
                        log(&format!("Переключаюсь на fallback-модель {}.", gcfg.daemon.fallback_model));
                        model_override = Some(gcfg.daemon.fallback_model.clone());
                    } else {
                        log(&format!(
                            "Лимит и на fallback-модели — сплю {} мин.",
                            gcfg.daemon.limit_sleep / 60
                        ));
                        DaemonStatus::set("limit_sleep", |_| {});
                        if runner::sleep_checking_stop(gcfg.daemon.limit_sleep) {
                            break 'outer;
                        }
                    }
                }
                Outcome::Ok => {
                    model_override = None;
                    if let Some(streak) = errors.clear(&project.name) {
                        log(&format!(
                            "[{}] Сессия прошла — серия из {} ошибок закончилась.",
                            project.name, streak.count
                        ));
                        if streak.notified {
                            telegram::notify(
                                &gcfg.telegram,
                                &format!(
                                    "✅ Автопилот: проект «{}» снова работает (до этого ошибок подряд: {}).",
                                    project.name, streak.count
                                ),
                            );
                        }
                    }
                }
                Outcome::Error(reason) => {
                    model_override = None;
                    on_session_error(&mut errors, &gcfg, project, &task, &reason);
                }
            }
            // После сессии — обход заново, с самого приоритетного проекта.
            break;
        }

        if !ran_session {
            // status.json обновляется каждый круг (updated_at = время последней проверки),
            // а в лог простой попадает один раз — иначе при опросе раз в минуту он
            // забивался бы одинаковыми строками.
            DaemonStatus::set("idle", |_| {});
            if !idle_logged {
                log(&format!(
                    "{} Проверяю трекеры каждые {}.",
                    if errors.is_empty() {
                        "Задач нет ни в одном активном проекте.".to_string()
                    } else {
                        format!(
                            "Проектов на паузе после ошибок: {}, в остальных задач нет.",
                            errors.problems().len()
                        )
                    },
                    human_secs(gcfg.daemon.no_task_sleep)
                ));
                idle_logged = true;
            }
            if runner::sleep_checking_stop(gcfg.daemon.no_task_sleep) {
                break;
            }
        }
    }

    DaemonStatus::set("stopped", |_| {});
    log("Автопилот-демон остановлен.");
    logger::flush();
    let _ = std::fs::remove_file(crate::registry::pid_file());
    if let Some(mut c) = caffeinate {
        let _ = c.kill();
    }
}

/// Ошибка сессии: проект на паузу, причина — в лог и `status.json`, после
/// `error_notify_after` ошибок подряд — сообщение оператору.
fn on_session_error(
    errors: &mut ErrorBook,
    gcfg: &GlobalConfig,
    project: &ProjectEntry,
    task: &Task,
    reason: &str,
) {
    let policy = Policy::from(&gcfg.daemon);
    let reason = logger::mask(reason);
    let rec = errors.record(&project.name, &task.gid, &task.name, &reason, policy, Local::now());
    let retry_at = rec.until.format("%H:%M:%S").to_string();
    log(&format!(
        "[{}] Ошибка №{} подряд — проект на паузе {} (до {retry_at}), остальные проекты продолжают работать.",
        project.name,
        rec.count,
        human_secs(rec.delay)
    ));
    DaemonStatus::set_problems(errors.problems());
    DaemonStatus::set("error", |st| {
        st.project = Some(project.name.clone());
        st.task_gid = Some(task.gid.clone());
        st.task_name = Some(task.name.clone());
        st.error = Some(reason.clone());
    });
    if rec.notify {
        log(&format!("[{}] Ошибок подряд: {} — уведомляю оператора.", project.name, rec.count));
        telegram::notify(
            &gcfg.telegram,
            &format!(
                "⚠️ Автопилот: в проекте «{name}» ошибок подряд: {count}.\n\
                 Задача: «{task}» ({id})\n\
                 Ошибка: {reason}\n\n\
                 Проект на паузе до {retry_at}; с каждой ошибкой пауза растёт (до {max}), \
                 остальные проекты работают. Попробовать сразу: /resume {name}",
                name = project.name,
                count = rec.count,
                task = task.name,
                id = task.display_id(),
                max = human_secs(policy.max),
            ),
        );
    }
}

/// `config.yaml` демона; битый файл не роняет демон, но и не подменяется молча
/// значениями по умолчанию — ошибка логируется (один раз, пока не изменится).
fn load_global_config() -> GlobalConfig {
    match GlobalConfig::load() {
        Ok(c) => {
            logger::cleared("config.yaml", "config.yaml снова читается.");
            c
        }
        Err(e) => {
            logger::changed(
                "config.yaml",
                &format!("config.yaml не читается, работаю со значениями по умолчанию: {e}"),
            );
            GlobalConfig::default()
        }
    }
}

fn mtime_of(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Интервал в человеко-читаемом виде: «45 с», «1 мин», «2 мин 30 с».
fn human_secs(secs: u64) -> String {
    match (secs / 60, secs % 60) {
        (0, s) => format!("{s} с"),
        (m, 0) => format!("{m} мин"),
        (m, s) => format!("{m} мин {s} с"),
    }
}
