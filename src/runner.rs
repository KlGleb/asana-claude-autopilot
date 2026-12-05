//! Выбор задачи и прогон одной агентской сессии (claude или codex) для одного проекта.
//!
//! Логика выбора: по всему workspace берутся задачи, назначенные на агента;
//!   - approved-секция → кандидат на выполнение;
//!   - известная не-approved секция (qa/blocked/…, кроме done) → §2.1: вернуть оператору;
//!   - секцию не сопоставить с ролью → «секции не соответствуют процессу» → вернуть оператору;
//!   - сабтаски и задачи без проекта пропускаются молча.
//!
//! Приоритет внутри проекта: in_progress → todo с дедлайном → reopen → todo.

use crate::engine::{self, Engine};
use crate::logger::{self, log};
use crate::registry::{stop_file, GlobalConfig, ProjectEntry};
use crate::{Client, Placement, Task};
use chrono::Local;
use regex::RegexBuilder;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub enum Outcome {
    Ok,
    /// Сессия не стартовала или упала; внутри — причина для лога, статуса и
    /// уведомления оператору. Демон ставит проект на паузу (см. `backoff`).
    Error(String),
    Limit,
    Stopped,
}

pub fn stop_requested() -> bool {
    stop_file().exists()
}

/// Сон с периодической проверкой STOP-файла. true = STOP найден.
pub fn sleep_checking_stop(secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if stop_requested() {
            return true;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    stop_requested()
}

fn append_line(path: &Path, line: &str) {
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Проверяет, разобрался ли человек с задачей после авто-блокировки: ищет наш
/// «ручной» комментарий и любую более позднюю историю (комментарий/реассайн),
/// оставленную НЕ агентом. Если такая есть — блокировка снята вручную.
fn was_manually_cleared(client: &Client, task_gid: &str) -> bool {
    let stories = match client.get_stories(task_gid) {
        Ok(s) => s,
        Err(e) => {
            log(&format!("Не удалось прочитать историю задачи {task_gid}: {e}"));
            return false;
        }
    };
    let agent = client.settings.agent_name.as_str();
    let marker = client.settings.manual_marker();
    let Some(block_at) = stories
        .iter()
        .filter(|s| s.is_comment() && s.author() == agent && s.text.contains(marker))
        .map(|s| s.created_at.clone())
        .max()
    else {
        return false;
    };
    stories
        .iter()
        .any(|s| s.created_at > block_at && s.author() != agent)
}

/// Возвращает задачу оператору: сначала переназначение, потом комментарий с
/// причиной. Порядок важен: если переназначить не удалось, задача останется на
/// агенте и попадёт сюда на следующем круге — комментарий, написанный заранее,
/// дублировался бы каждую минуту. false = задача осталась на агенте.
fn return_to_operator(client: &Client, project: &ProjectEntry, task: &Task, comment: &str) -> bool {
    let key = format!("return:{}:{}", project.name, task.gid);
    if let Err(e) = client.set_assignee(&task.gid, Some(&client.settings.operator_gid)) {
        logger::changed(
            &key,
            &format!("[{}] «{}»: не удалось переназначить на оператора: {e}", project.name, task.name),
        );
        return false;
    }
    logger::cleared(&key, &format!("[{}] «{}»: переназначена на оператора.", project.name, task.name));
    if let Err(e) = client.add_comment(&task.gid, comment) {
        log(&format!("[{}] «{}»: комментарий не добавлен: {e}", project.name, task.name));
    }
    true
}

/// Выбор задачи проекта (с побочными эффектами: возврат оператору задач из
/// неправильных секций, авто-blocked по эвристике ручных действий).
pub fn select_task(client: &Client, project: &ProjectEntry) -> Option<(Task, Placement)> {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let settings = &client.settings;

    // Трекер опрашивается каждую минуту — его недоступность логируем один раз,
    // пока текст ошибки не изменится, и один раз отмечаем восстановление.
    let tracker_key = format!("tasks:{}", project.name);
    let tasks = match client.get_assigned_tasks() {
        Ok(t) => {
            logger::cleared(&tracker_key, &format!("[{}] Трекер снова отвечает.", project.name));
            t
        }
        Err(e) => {
            logger::changed(
                &tracker_key,
                &format!("[{}] Не удалось получить задачи агента: {e}", project.name),
            );
            return None;
        }
    };

    let mut runnable: Vec<(Task, Placement)> = Vec::new();
    for t in tasks {
        if t.completed {
            continue;
        }
        // Запрос уже фильтрует по assignee, но подстрахуемся.
        if t.assignee_gid() != Some(settings.agent_gid.as_str()) {
            continue;
        }
        // Сабтаска обрабатывается через контекст родителя, а не сама по себе.
        if t.is_subtask() {
            continue;
        }

        if let Some(p) = client.approved_placement(&t) {
            runnable.push((t, p));
            continue;
        }

        // Не в рабочей секции: разбираем причину.
        match client.placement(&t) {
            // Не карточка доски (задача без проекта) — не наша забота, не трогаем.
            None => continue,
            Some(p) if p.role.is_some() => {
                let role = p.role.as_deref().unwrap();
                // done трогать бессмысленно — работы по ней никто не ждёт.
                if role == "done" {
                    continue;
                }
                log(&format!(
                    "[{}] §2.1: «{}» в секции {} → возвращаю оператору",
                    project.name, t.name, p.section_name
                ));
                return_to_operator(client, project, &t, &settings.msg_not_approved(&p.section_name));
            }
            // Есть проект, но секция не сопоставлена с ролью → секции не соответствуют процессу.
            Some(_) => {
                log(&format!(
                    "[{}] Секции не соответствуют процессу: «{}» → возвращаю оператору",
                    project.name, t.name
                ));
                return_to_operator(client, project, &t, &settings.msg_mismatch());
            }
        }
    }

    // --- Приоритеты внутри проекта ---
    let role_is = |p: &Placement, r: &str| p.role.as_deref() == Some(r);
    let mut queue: Vec<(Task, Placement)> = Vec::new();

    // 1) in_progress
    for (t, p) in runnable.iter().filter(|(_, p)| role_is(p, "in_progress")) {
        queue.push((t.clone(), p.clone()));
    }
    // 2) todo с дедлайном <= сегодня (раньше — первее)
    let mut due: Vec<&(Task, Placement)> = runnable
        .iter()
        .filter(|(t, p)| {
            role_is(p, "todo") && t.due_on.as_deref().map(|d| d <= today.as_str()).unwrap_or(false)
        })
        .collect();
    due.sort_by(|a, b| a.0.due_on.cmp(&b.0.due_on));
    for (t, p) in &due {
        queue.push((t.clone(), p.clone()));
    }
    // 3) reopen
    for (t, p) in runnable.iter().filter(|(_, p)| role_is(p, "reopen")) {
        queue.push((t.clone(), p.clone()));
    }
    // 4) остальные todo
    for (t, p) in runnable
        .iter()
        .filter(|(t, p)| role_is(p, "todo") && !due.iter().any(|d| d.0.gid == t.gid))
    {
        queue.push((t.clone(), p.clone()));
    }

    for (task, placement) in queue {
        // Эвристика: явные ручные действия → сразу в blocked
        let notes_lower = task.notes.to_lowercase();
        let manual_trigger = !settings.manual_keywords.is_empty()
            && settings
                .manual_keywords
                .iter()
                .any(|w| notes_lower.contains(w));
        if manual_trigger {
            if was_manually_cleared(client, &task.gid) {
                log(&format!(
                    "[{}] «{}» триггерит эвристику ручных действий, но уже переоткрыта с комментарием после блокировки → беру в работу",
                    project.name, task.name
                ));
            } else {
                log(&format!("[{}] «{}» требует ручных действий → blocked", project.name, task.name));
                if return_to_operator(client, project, &task, settings.msg_manual()) {
                    if let Err(e) = client.move_task_to_role(&task.gid, &placement.project_gid, "blocked") {
                        log(&format!("[{}] «{}»: не удалось переместить в blocked: {e}", project.name, task.name));
                    }
                }
                continue;
            }
        }
        return Some((task, placement));
    }
    None
}

/// Модель и эффорт сессии для движка `engine`. Источники по убыванию приоритета:
/// custom fields задачи (имена из `fields:` в autopilot.yaml, по умолчанию
/// «Model»/«Effort», TASKS-11) → директивы в тексте («model: sonnet»,
/// «effort: high», «Sonnet, medium effort») → значения по умолчанию.
///
/// Claude: модель — алиас claude CLI, по умолчанию fable (всегда Some).
/// Codex: алиасы Claude игнорируются, берётся только id модели OpenAI
/// («model: gpt-5.1-codex»); по умолчанию — `codex.model` проекта, иначе None
/// (дефолт самого codex). Эффорт без значения — «-».
fn extract_model_and_effort(
    settings: &crate::Settings,
    engine: Engine,
    task: &Task,
    text: &str,
) -> (Option<String>, String) {
    let re = |p: &str| RegexBuilder::new(p).case_insensitive(true).build().unwrap();
    let model_re = re(r"(?:модель|model):\s*(opus|sonnet|haiku|fable)");
    let any_model_re = re(r"(?:модель|model):\s*\**\s*([a-z0-9][a-z0-9._:\-]*)");
    let effort_re = re(r"(?:эффорт|effort):\s*(low|medium|high|xhigh|max)");
    let free_re = re(r"\b(opus|sonnet|haiku|fable)\b[\s,]+(low|medium|high|xhigh|max)\s+effort");

    let field = |name: &str| task.field(name).map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty());

    let free = free_re.captures(text);
    let model_field = field(&settings.model_field).filter(|v| {
        let ok = engine.accepts_model(v);
        if !ok {
            log(&format!(
                "Поле «{}» = «{v}» не подходит движку {} — игнорирую",
                settings.model_field,
                engine.name()
            ));
        }
        ok
    });
    let model = match engine {
        Engine::Claude => Some(
            model_field
                .or_else(|| model_re.captures(text).map(|c| c[1].to_lowercase()))
                .or_else(|| free.as_ref().map(|c| c[1].to_lowercase()))
                .unwrap_or_else(|| "fable".into()),
        ),
        Engine::Codex => model_field
            .or_else(|| {
                any_model_re
                    .captures_iter(text)
                    .map(|c| c[1].to_lowercase())
                    .find(|m| engine::looks_like_openai_model(m))
            })
            .or_else(|| settings.codex.model.clone()),
    };
    let effort = field(&settings.effort_field)
        .filter(|v| {
            let ok = crate::EFFORT_OPTIONS.contains(&v.as_str());
            if !ok {
                log(&format!(
                    "Поле «{}» = «{v}» не входит в {} — игнорирую",
                    settings.effort_field,
                    crate::EFFORT_OPTIONS.join("/")
                ));
            }
            ok
        })
        .or_else(|| effort_re.captures(text).map(|c| c[1].to_lowercase()))
        .or_else(|| free.as_ref().map(|c| c[2].to_lowercase()))
        .unwrap_or_else(|| "-".into());
    (model, effort)
}

/// Параметры сессии по задаче: движок, модель, эффорт. `model_override` (fallback
/// демона при лимите, напр. opus) применяется, только если подходит движку.
fn session_params(
    settings: &crate::Settings,
    task: &Task,
    text: &str,
    model_override: Option<&str>,
) -> (Engine, Option<String>, String) {
    let engine = engine::select_engine(task.field(&settings.engine_field), text, settings.engine);
    let (mut model, effort) = extract_model_and_effort(settings, engine, task, text);
    if let Some(m) = model_override {
        if engine.accepts_model(m) {
            model = Some(m.to_string());
        } else {
            log(&format!("Fallback-модель {m} не подходит движку {} — оставляю {:?}", engine.name(), model));
        }
    }
    (engine, model, effort)
}

/// Прогоняет одну агентскую сессию (claude или codex) по уже выбранной задаче. Пишет status.json,
/// лог сессии — в `<проект>/autopilot/logs/session-*.log`.
pub fn run_session(
    project: &ProjectEntry,
    client: &Client,
    gcfg: &GlobalConfig,
    task: &Task,
    placement: &Placement,
    model_override: Option<&str>,
) -> Outcome {
    use crate::registry::DaemonStatus;

    let apdir = project.autopilot_dir();
    // Любая ошибка подготовки возвращается с путём и текстом ОС: в инциденте
    // AUTOPILOT-4 причина терялась, и сутки горячего цикла остались без диагноза.
    let fail = |what: String| {
        log(&format!("[{}] {what}", project.name));
        Outcome::Error(what)
    };
    for dir in [project.state_dir(), project.logs_dir()] {
        if let Err(e) = fs::create_dir_all(&dir) {
            return fail(format!("Не удалось создать каталог {}: {}", dir.display(), io_reason(&e)));
        }
    }

    let role = placement.role.clone().unwrap_or_else(|| "todo".into());

    // Полный контекст: описание + сабтаски + комментарии + история + связанные задачи
    let full_task = client.get_task(&task.gid).unwrap_or_else(|e| {
        log(&format!(
            "[{}] Не удалось перечитать задачу {} ({e}) — беру данные из списка задач",
            project.name,
            task.display_id()
        ));
        task.clone()
    });
    let context = match client.build_task_context(&full_task, &role) {
        Ok(c) => c,
        Err(e) => {
            return fail(format!("Не удалось собрать контекст задачи {}: {e}", task.display_id()));
        }
    };
    let context_path = project.state_dir().join("current-task.md");
    if let Err(e) = fs::write(&context_path, &context) {
        return fail(format!("Не удалось записать {}: {}", context_path.display(), io_reason(&e)));
    }

    let (engine, model, effort) = session_params(&client.settings, &full_task, &context, model_override);
    let model_label = model.clone().unwrap_or_else(|| "по умолчанию".into());
    log(&format!(
        "[{}] Выбрана задача: {} ({}) — проект «{}», секция {}",
        project.name, task.name, task.gid, placement.project_name, placement.section_name
    ));
    log(&format!(
        "[{}] Движок: {}, Модель: {model_label}, Эффорт: {effort}",
        project.name,
        engine.name()
    ));

    // Промпт и лог сессии готовим ДО перемещения задачи: если сессия не может
    // стартовать из-за файлов проекта, задача остаётся в своей секции.
    let prompt_path = apdir.join(&client.settings.prompt_file);
    let prompt = match fs::read_to_string(&prompt_path) {
        Ok(p) => p,
        Err(e) => {
            return fail(format!("Не удалось прочитать промпт {}: {}", prompt_path.display(), io_reason(&e)));
        }
    };

    let log_path = project
        .logs_dir()
        .join(format!("session-{}.log", Local::now().format("%Y%m%d-%H%M%S")));
    let session_out = fs::File::create(&log_path).and_then(|f| Ok((f.try_clone()?, f)));
    let (log_out, log_err) = match session_out {
        Ok(pair) => pair,
        Err(e) => {
            return fail(format!("Не удалось создать лог сессии {}: {}", log_path.display(), io_reason(&e)));
        }
    };

    if role != "in_progress" {
        if let Err(e) = client.move_task_to_role(&task.gid, &placement.project_gid, "in_progress") {
            log(&format!("[{}] Не удалось переместить в in_progress: {e}", project.name));
        }
    }

    let mut cmd = match engine {
        Engine::Claude => {
            let mut c = Command::new("claude");
            c.args(engine::claude_args(
                &prompt,
                model.as_deref().unwrap_or("fable"),
                &effort,
                &gcfg.daemon.fallback_model,
            ))
            .stdin(Stdio::null());
            c
        }
        Engine::Codex => {
            let mut c = Command::new("codex");
            c.args(engine::codex_args(
                &project.dir.display().to_string(),
                model.as_deref(),
                Some(effort.as_str()),
                &client.settings.codex.extra_args,
            ))
            // Промпт — в stdin (последний аргумент `-`).
            .stdin(Stdio::piped());
            c
        }
    };
    cmd.current_dir(&project.dir)
        .env("AUTOPILOT_DIR", &apdir) // чтобы глобальная `asana` находила конфиг проекта
        .stdout(log_out)
        .stderr(log_err);

    let status_model = match engine {
        Engine::Claude => model_label.clone(),
        Engine::Codex => format!("codex/{model_label}"),
    };
    log(&format!(
        "[{}] Запуск {} (модель: {model_label}) -> {}",
        project.name,
        engine.title(),
        log_path.display()
    ));
    DaemonStatus::set("session", |st| {
        st.project = Some(project.name.clone());
        st.task_gid = Some(task.gid.clone());
        st.task_name = Some(task.name.clone());
        st.model = Some(status_model.clone());
        st.session_log = Some(log_path.display().to_string());
    });

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return fail(format!(
                "Не удалось запустить {} в {}: {}",
                engine.name(),
                project.dir.display(),
                io_reason(&e)
            ));
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        // Пишем в отдельном потоке: большой промпт не должен блокировать watchdog.
        let prompt = prompt.clone();
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }

    // Ожидание с хард-таймаутом
    let timeout = gcfg.daemon.session_timeout;
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut timed_out = false;
    let exit_code: i32 = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    log(&format!("[{}] Сессия превысила {timeout}с — убита по таймауту.", project.name));
                    let _ = child.kill();
                    let _ = child.wait();
                    append_line(
                        &log_path,
                        &format!("\n== WATCHDOG: сессия превысила {timeout}с, убита =="),
                    );
                    break -1;
                }
                std::thread::sleep(Duration::from_secs(5));
            }
            Err(e) => {
                log(&format!("[{}] try_wait error: {e}", project.name));
                break -1;
            }
        }
    };

    let tail = match fs::read_to_string(&log_path) {
        Ok(content) => {
            let lines: Vec<&str> = content.lines().collect();
            lines[lines.len().saturating_sub(10)..].join("\n")
        }
        Err(e) => {
            log(&format!("[{}] Не удалось прочитать лог сессии {}: {e}", project.name, log_path.display()));
            String::new()
        }
    };
    logger::block(&tail);

    if exit_code == 0 {
        log(&format!("[{}] Сессия успешно завершена.", project.name));
        std::thread::sleep(Duration::from_secs(10));
        return Outcome::Ok;
    }

    let limit_re = RegexBuilder::new(
        r"usage limit|limit reached|rate.?limit|session limit|hit your|out of usage credits|usage credits|out of credits|credit balance",
    )
    .case_insensitive(true)
    .build()
    .unwrap();
    if limit_re.is_match(&tail) {
        log(&format!("[{}] Похоже, упёрлись в лимит трат — не считаем сессию продуктивной.", project.name));
        return Outcome::Limit;
    }

    if stop_requested() {
        return Outcome::Stopped;
    }
    // Паузу перед повтором выдерживает демон (backoff по проекту), а не эта
    // функция: пока проект ждёт, остальные продолжают получать задачи.
    let what = if timed_out {
        format!("Сессия убита по таймауту {timeout} с")
    } else {
        format!("{} завершился с ошибкой (код {exit_code}), не похоже на лимит", engine.title())
    };
    fail(format!("{what}. Лог сессии: {}", log_path.display()))
}

/// Текст ошибки ввода-вывода; для отказа в доступе — с подсказкой про macOS.
/// Долго живущий демон может потерять выданный ему доступ к `~/Documents` и
/// другим защищённым каталогам (TCC) — тогда помогает только перезапуск.
fn io_reason(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        format!(
            "{e}. Если из терминала путь доступен — вероятно, macOS отозвала у демона \
             доступ к каталогу (TCC); помогает перезапуск демона"
        )
    } else {
        e.to_string()
    }
}

/// Последний лог сессии проекта (для status/logs/telegram).
pub fn latest_session_log(project: &ProjectEntry) -> Option<PathBuf> {
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(project.logs_dir())
        .ok()?
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with("session-") && n.ends_with(".log")
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            Some((meta.modified().ok()?, e.path()))
        })
        .collect();
    logs.sort_by_key(|(t, _)| *t);
    logs.pop().map(|(_, p)| p)
}

/// Хвост файла в N строк.
pub fn tail_file(path: &Path, n: usize) -> String {
    let content = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CodexSettings, FieldValue, Settings, Tracker};

    fn settings() -> Settings {
        Settings {
            tracker: Tracker::GlebTasks,
            token: String::new(),
            base_url: String::new(),
            workspace: String::new(),
            workspace_key: "TASKS".into(),
            operator_gid: String::new(),
            operator_label: "gleb".into(),
            agent_gid: String::new(),
            agent_name: "Claude Code".into(),
            agent_label: "claude".into(),
            sections: Vec::new(),
            approved: Vec::new(),
            manual_keywords: Vec::new(),
            comment_language: "ru".into(),
            prompt_file: "prompt.md".into(),
            mismatch_comment: None,
            model_field: "Model".into(),
            effort_field: "Effort".into(),
            engine_field: "Engine".into(),
            engine: Engine::Claude,
            codex: CodexSettings::default(),
        }
    }

    fn codex_settings(default_model: Option<&str>) -> Settings {
        Settings {
            engine: Engine::Codex,
            codex: CodexSettings { model: default_model.map(String::from), extra_args: Vec::new() },
            ..settings()
        }
    }

    fn task_with(fields: &[(&str, &str)]) -> Task {
        Task {
            custom_fields: fields
                .iter()
                .map(|(n, v)| FieldValue { name: n.to_string(), value: v.to_string(), ..Default::default() })
                .collect(),
            ..Default::default()
        }
    }

    fn me(s: &Settings, engine: Engine, task: &Task, text: &str) -> (Option<String>, String) {
        extract_model_and_effort(s, engine, task, text)
    }

    fn pair(m: &str, e: &str) -> (Option<String>, String) {
        (Some(m.into()), e.into())
    }

    #[test]
    fn defaults_when_nothing_is_set() {
        assert_eq!(me(&settings(), Engine::Claude, &task_with(&[]), "просто текст"), pair("fable", "-"));
    }

    #[test]
    fn fields_win_over_text_directives() {
        let task = task_with(&[("model", "Sonnet"), ("EFFORT", "xhigh")]);
        assert_eq!(me(&settings(), Engine::Claude, &task, "model: opus\neffort: low"), pair("sonnet", "xhigh"));
    }

    #[test]
    fn text_directives_fill_what_fields_leave_empty() {
        let task = task_with(&[("Effort", "max")]);
        assert_eq!(me(&settings(), Engine::Claude, &task, "модель: haiku"), pair("haiku", "max"));
        assert_eq!(me(&settings(), Engine::Claude, &task_with(&[]), "Sonnet, medium effort"), pair("sonnet", "medium"));
    }

    #[test]
    fn unknown_field_values_are_ignored() {
        let task = task_with(&[("Model", "gpt"), ("Effort", "ultra")]);
        assert_eq!(me(&settings(), Engine::Claude, &task, "effort: high"), pair("fable", "high"));
        // id модели OpenAI для claude не годится.
        assert_eq!(me(&settings(), Engine::Claude, &task_with(&[]), "model: gpt-5"), pair("fable", "-"));
    }

    #[test]
    fn codex_ignores_claude_models_and_falls_back_to_default() {
        let s = codex_settings(Some("gpt-5.1-codex"));
        let task = task_with(&[("Model", "opus"), ("Effort", "high")]);
        assert_eq!(me(&s, Engine::Codex, &task, "model: sonnet"), pair("gpt-5.1-codex", "high"));
        // Без codex.model — дефолт самого codex (None).
        let s = codex_settings(None);
        assert_eq!(me(&s, Engine::Codex, &task_with(&[]), "Sonnet, medium effort"), (None, "medium".into()));
    }

    #[test]
    fn codex_takes_openai_models_from_fields_and_text() {
        let s = codex_settings(Some("gpt-5.1-codex"));
        assert_eq!(me(&s, Engine::Codex, &task_with(&[("Model", "o3")]), "model: gpt-5"), pair("o3", "-"));
        assert_eq!(me(&s, Engine::Codex, &task_with(&[]), "model: opus\nmodel: GPT-5"), pair("gpt-5", "-"));
    }

    #[test]
    fn session_params_pick_engine_and_respect_override() {
        // Проект на claude, задача просит codex директивой; fallback opus к codex не применяется.
        let task = task_with(&[]);
        let (e, m, _) = session_params(&settings(), &task, "engine: codex", Some("opus"));
        assert_eq!((e, m), (Engine::Codex, None));
        // Поле Engine задачи перекрывает engine: codex проекта.
        let task = task_with(&[("Engine", "claude")]);
        let (e, m, _) = session_params(&codex_settings(None), &task, "", Some("opus"));
        assert_eq!((e, m.as_deref()), (Engine::Claude, Some("opus")));
        // Проект на codex по умолчанию.
        let (e, m, _) = session_params(&codex_settings(Some("gpt-5")), &task_with(&[]), "", None);
        assert_eq!((e, m.as_deref()), (Engine::Codex, Some("gpt-5")));
    }
}
