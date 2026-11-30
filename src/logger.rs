//! Лог демона: единая точка записи для всех потоков (цикл демона, Telegram-бот).
//!
//! Что делает сверх `println!`:
//! - **маскирует секреты** — токен Telegram-бота (по шаблону `123456:AA…`) и все
//!   зарегистрированные через [`add_secret`] значения никогда не попадают в лог;
//! - **схлопывает повторы** — одна и та же строка подряд пишется один раз, затем
//!   раз в [`REPEAT_FLUSH`] добавляется итог «повторилась ещё N раз»;
//! - **ротирует файл** — как только `daemon.log` дорастает до лимита, он уходит в
//!   `daemon.log.1` (старые сдвигаются до `.N`, лишние удаляются).
//!
//! Режимы: по умолчанию пишет в stdout (CLI, `autopilot run`); фоновый демон
//! вызывает [`init_file`] и пишет прямо в `daemon.log`.
//!
//! Ротация сделана как «копия + усечение», а не переименование: в тот же файл
//! дописывают stdout/stderr демона, унаследованные дочерними процессами, и
//! сторонние скрипты (`>> daemon.log`). Все они открыли файл с O_APPEND, поэтому
//! после усечения продолжают писать с начала, а не в переименованный архив.

use chrono::Local;
use regex::Regex;
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Лимит размера `daemon.log` по умолчанию, МБ (`daemon.log_max_mb`).
pub const DEFAULT_MAX_MB: u64 = 5;
/// Сколько архивов `daemon.log.N` хранить по умолчанию (`daemon.log_keep`).
pub const DEFAULT_KEEP: usize = 3;
/// Как часто напоминать в логе о строке, которая продолжает повторяться.
pub const REPEAT_FLUSH: Duration = Duration::from_secs(600);

/// Чем заменяется секрет в тексте.
const MASK: &str = "***";

struct Sink {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
}

/// Состояние логгера. Глобальный экземпляр — [`global`]; в тестах создаётся свой.
pub struct Logger {
    /// None — stdout.
    sink: Option<Sink>,
    secrets: Vec<String>,
    /// Последняя записанная строка (без метки времени) и число её повторов,
    /// ещё не отражённых в логе.
    last: Option<String>,
    repeats: u64,
    last_repeat_at: String,
    last_emit: Instant,
    /// Последнее сообщение по ключу — для [`Logger::changed`]/[`Logger::cleared`].
    states: HashMap<String, String>,
}

impl Default for Logger {
    fn default() -> Self {
        Logger {
            sink: None,
            secrets: Vec::new(),
            last: None,
            repeats: 0,
            last_repeat_at: String::new(),
            last_emit: Instant::now(),
            states: HashMap::new(),
        }
    }
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Токен бота: <id бота>:<35 символов>. Перед ним в URL стоит «bot», поэтому
    // границу слова слева не требуем.
    RE.get_or_init(|| Regex::new(r"\d{6,}:[A-Za-z0-9_-]{30,}").unwrap())
}

/// Убирает из текста токены Telegram-ботов и перечисленные секреты.
pub fn mask_with(text: &str, secrets: &[String]) -> String {
    let mut out = token_re().replace_all(text, MASK).into_owned();
    for s in secrets {
        if out.contains(s.as_str()) {
            out = out.replace(s.as_str(), MASK);
        }
    }
    out
}

fn archive(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

impl Logger {
    pub fn to_file(path: PathBuf, max_bytes: u64, keep: usize) -> Logger {
        Logger { sink: Some(Sink { path, max_bytes, keep }), ..Default::default() }
    }

    pub fn set_limits(&mut self, max_bytes: u64, keep: usize) {
        if let Some(s) = &mut self.sink {
            s.max_bytes = max_bytes;
            s.keep = keep;
        }
    }

    /// Секреты короче 8 символов не регистрируем: замена таких подстрок портила бы лог.
    pub fn add_secret(&mut self, secret: &str) {
        let secret = secret.trim();
        if secret.len() >= 8 && !self.secrets.iter().any(|s| s == secret) {
            self.secrets.push(secret.to_string());
        }
    }

    pub fn mask(&self, text: &str) -> String {
        mask_with(text, &self.secrets)
    }

    /// Строка лога с меткой времени. Точный повтор предыдущей строки не пишется,
    /// а считается (см. [`REPEAT_FLUSH`]).
    pub fn log(&mut self, msg: &str) {
        self.log_at(msg, Instant::now());
    }

    fn log_at(&mut self, msg: &str, now: Instant) {
        let msg = self.mask(msg);
        if self.last.as_deref() == Some(msg.as_str()) {
            self.repeats += 1;
            self.last_repeat_at = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
            if now.duration_since(self.last_emit) >= REPEAT_FLUSH {
                self.flush_at(now);
            }
            return;
        }
        self.flush_at(now);
        self.write(&format!("[{}] {msg}\n", Local::now().format("%Y-%m-%d %H:%M:%S")));
        self.last = Some(msg);
        self.last_emit = now;
    }

    /// Многострочный блок как есть (хвост лога сессии): без метки времени и без
    /// схлопывания, но с маскировкой секретов.
    pub fn block(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.flush_at(Instant::now());
        let text = self.mask(text);
        self.write(&format!("{}\n", text.trim_end_matches('\n')));
        self.last = None;
    }

    /// Пишет сообщение, только если оно отличается от прошлого под тем же ключом:
    /// для ошибок, которые повторяются на каждом круге опроса.
    pub fn changed(&mut self, key: &str, msg: &str) {
        if self.states.get(key).map(String::as_str) != Some(msg) {
            self.states.insert(key.to_string(), msg.to_string());
            self.log(msg);
        }
    }

    /// Ошибка под ключом ушла: если она была залогирована — пишет `msg` один раз.
    pub fn cleared(&mut self, key: &str, msg: &str) {
        if self.states.remove(key).is_some() {
            self.log(msg);
        }
    }

    /// Дописывает итог по несхлопнутым повторам (перед другой строкой и при выходе).
    pub fn flush(&mut self) {
        self.flush_at(Instant::now());
    }

    fn flush_at(&mut self, now: Instant) {
        if self.repeats == 0 {
            return;
        }
        let line = format!(
            "[{}] ↑ предыдущая строка повторилась ещё {} раз (последний — {})\n",
            Local::now().format("%Y-%m-%d %H:%M:%S"),
            self.repeats,
            self.last_repeat_at
        );
        self.repeats = 0;
        self.last_emit = now;
        self.write(&line);
    }

    fn write(&mut self, text: &str) {
        let Some(sink) = &self.sink else {
            print!("{text}");
            let _ = std::io::stdout().flush();
            return;
        };
        let rotate_note = match std::fs::metadata(&sink.path) {
            Ok(m) if m.len() >= sink.max_bytes => Some(rotate(sink)),
            _ => None,
        };
        // Файл открывается на каждую запись: строк мало, зато логгер переживает
        // ротацию, усечение и удаление файла извне.
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&sink.path);
        match file {
            Ok(mut f) => {
                if let Some(note) = rotate_note {
                    let _ = f.write_all(note.as_bytes());
                }
                let _ = f.write_all(text.as_bytes());
            }
            // Лог недоступен — остаётся только stderr (у демона это тот же файл,
            // у `autopilot run` — терминал).
            Err(e) => eprint!("[logger] не могу открыть {}: {e}\n{text}", sink.path.display()),
        }
    }
}

/// Ротация: `log` → `log.1` → … → `log.<keep>`, сам файл усекается до нуля.
/// Возвращает строку-пометку для начала нового файла.
fn rotate(sink: &Sink) -> String {
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
    let path = &sink.path;
    let mut problem = String::new();
    if sink.keep > 0 {
        for n in (1..sink.keep).rev() {
            let from = archive(path, n);
            if from.exists() {
                let _ = std::fs::rename(&from, archive(path, n + 1));
            }
        }
        if let Err(e) = std::fs::copy(path, archive(path, 1)) {
            problem = format!(" (архив {} не записан: {e})", archive(path, 1).display());
        }
    }
    // Архивы сверх лимита (если `log_keep` уменьшили) — удаляем.
    for n in sink.keep + 1..sink.keep + 20 {
        let extra = archive(path, n);
        if extra.exists() {
            let _ = std::fs::remove_file(extra);
        }
    }
    if let Err(e) = std::fs::OpenOptions::new().write(true).open(path).and_then(|f| f.set_len(0)) {
        problem.push_str(&format!(" (не удалось усечь {}: {e})", path.display()));
    }
    format!(
        "[{ts}] Лог достиг лимита {} — ротация, архивов хранится: {}{problem}\n",
        human_bytes(sink.max_bytes),
        sink.keep
    )
}

fn human_bytes(b: u64) -> String {
    if b >= 1024 * 1024 {
        format!("{} МБ", b / (1024 * 1024))
    } else {
        format!("{} КБ", b / 1024)
    }
}

// ============================ Глобальный логгер ============================

fn global() -> std::sync::MutexGuard<'static, Logger> {
    static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();
    LOGGER
        .get_or_init(|| Mutex::new(Logger::default()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Переводит логгер в файловый режим (фоновый демон → `daemon.log`).
pub fn init_file(path: PathBuf) {
    global().sink = Some(Sink { path, max_bytes: DEFAULT_MAX_MB * 1024 * 1024, keep: DEFAULT_KEEP });
}

/// Лимиты ротации из `config.yaml` (перечитывается демоном на каждом круге).
pub fn set_limits(max_mb: u64, keep: usize) {
    global().set_limits(max_mb.max(1) * 1024 * 1024, keep);
}

pub fn add_secret(secret: &str) {
    global().add_secret(secret);
}

/// Текст без секретов — для сообщений, которые уходят мимо лога (Telegram, status.json).
pub fn mask(text: &str) -> String {
    global().mask(text)
}

pub fn log(msg: &str) {
    global().log(msg);
}

pub fn block(text: &str) {
    global().block(text);
}

pub fn changed(key: &str, msg: &str) {
    global().changed(key, msg);
}

pub fn cleared(key: &str, msg: &str) {
    global().cleared(key, msg);
}

pub fn flush() {
    global().flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("autopilot-logger-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("daemon.log")
    }

    fn lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path).unwrap_or_default().lines().map(String::from).collect()
    }

    #[test]
    fn telegram_token_is_masked_everywhere() {
        let token = "1234567890:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw_";
        let url_error = format!(
            "[telegram] getUpdates: https://api.telegram.org/bot{token}/getUpdates: Network Error: timed out"
        );
        let masked = mask_with(&url_error, &[]);
        assert!(!masked.contains(token), "{masked}");
        assert!(masked.contains("api.telegram.org/bot***/getUpdates"), "{masked}");
        // Обычные «число:текст» (время, id задач) не трогаем.
        assert_eq!(mask_with("[2026-11-30 21:17:28] pid 8662", &[]), "[2026-11-30 21:17:28] pid 8662");
    }

    #[test]
    fn registered_secrets_are_masked() {
        let mut l = Logger::default();
        l.add_secret("short"); // слишком короткий — игнорируется
        l.add_secret("gt_live_0123456789abcdef");
        assert_eq!(l.mask("key gt_live_0123456789abcdef short"), "key *** short");
    }

    #[test]
    fn repeats_are_collapsed_into_a_summary() {
        let path = temp_log("repeats");
        let mut l = Logger::to_file(path.clone(), 1024 * 1024, 3);
        for _ in 0..1000 {
            l.log("[owncup] Не удалось записать current-task.md");
        }
        l.log("другая строка");
        let got = lines(&path);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].ends_with("[owncup] Не удалось записать current-task.md"));
        assert!(got[1].contains("повторилась ещё 999 раз"), "{}", got[1]);
        assert!(got[2].ends_with("другая строка"));
    }

    #[test]
    fn long_running_repeat_is_reported_periodically() {
        let path = temp_log("periodic");
        let mut l = Logger::to_file(path.clone(), 1024 * 1024, 3);
        let t0 = Instant::now();
        l.log_at("одно и то же", t0);
        l.log_at("одно и то же", t0 + Duration::from_secs(60));
        assert_eq!(lines(&path).len(), 1);
        l.log_at("одно и то же", t0 + REPEAT_FLUSH + Duration::from_secs(1));
        let got = lines(&path);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[1].contains("повторилась ещё 2 раз"));
        // Счётчик сброшен: следующий итог — только через REPEAT_FLUSH.
        l.log_at("одно и то же", t0 + REPEAT_FLUSH + Duration::from_secs(2));
        assert_eq!(lines(&path).len(), 2);
    }

    #[test]
    fn file_is_rotated_and_archives_are_bounded() {
        let path = temp_log("rotate");
        let max = 2000u64;
        let mut l = Logger::to_file(path.clone(), max, 2);
        for i in 0..400 {
            l.log(&format!("строка номер {i} — достаточно длинная, чтобы файл быстро рос"));
        }
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        // Лимит проверяется перед записью, так что файл превышает его не больше чем на одну строку.
        assert!(size(&path) < max + 300, "daemon.log = {}", size(&path));
        assert!(archive(&path, 1).exists() && archive(&path, 2).exists());
        assert!(!archive(&path, 3).exists(), "архивов должно быть не больше keep");
        assert!(size(&archive(&path, 1)) < max + 300);
        assert!(lines(&path)[0].contains("ротация"));
        // Последняя строка — в текущем файле, ничего не потеряно на стыке.
        assert!(lines(&path).last().unwrap().contains("строка номер 399"));
    }

    #[test]
    fn rotation_keeps_appending_writers_working() {
        // Сторонний писатель с O_APPEND (stdout демона) после усечения пишет в начало
        // нового файла, а не в «дыру» на старом смещении.
        let path = temp_log("append");
        let mut outside = std::fs::OpenOptions::new().create(true).append(true).open(&path).unwrap();
        outside.write_all(&vec![b'x'; 3000]).unwrap();
        let mut l = Logger::to_file(path.clone(), 2000, 1);
        l.log("после ротации");
        outside.write_all(b"panic output\n").unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.len() < 500, "файл не усечён: {} байт", content.len());
        assert!(content.contains("после ротации") && content.ends_with("panic output\n"));
        assert_eq!(std::fs::metadata(archive(&path, 1)).unwrap().len(), 3000);
    }

    #[test]
    fn changed_logs_only_transitions() {
        let path = temp_log("changed");
        let mut l = Logger::to_file(path.clone(), 1024 * 1024, 1);
        l.changed("tasks:a", "A: трекер недоступен");
        l.changed("tasks:b", "B: трекер недоступен");
        l.changed("tasks:a", "A: трекер недоступен");
        l.changed("tasks:b", "B: трекер недоступен");
        l.cleared("tasks:a", "A: снова отвечает");
        l.cleared("tasks:a", "A: снова отвечает");
        l.cleared("tasks:c", "C: снова отвечает");
        let got = lines(&path);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[2].ends_with("A: снова отвечает"));
    }
}
