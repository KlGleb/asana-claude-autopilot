//! Паузы после ошибок сессий (AUTOPILOT-4).
//!
//! Если сессия проекта не стартовала или упала, проект ставится на паузу, а демон
//! идёт дальше по приоритетам — сломанный проект больше не блокирует остальные и
//! не крутит горячий цикл. Пауза растёт экспоненциально (`error_backoff` × 2ⁿ⁻¹,
//! но не дольше `error_backoff_max`); после `error_notify_after` ошибок подряд
//! оператор получает уведомление в Telegram. Успешная сессия серию обнуляет.
//!
//! Серия считается по проекту: ошибки подготовки сессии (нет доступа к `state/`,
//! нет промпта, не запускается `claude`) от задачи не зависят, а при выборе задач
//! демон и так детерминированно возвращается к той же задаче.
//!
//! Состояние живёт только в памяти демона: перезапуск — это «попробовать заново».

use crate::registry::{DaemonCfg, Problem};
use chrono::{DateTime, Duration, Local};
use std::collections::HashMap;

/// Параметры пауз (из `daemon:` в `config.yaml`).
#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// Пауза после первой ошибки, сек.
    pub base: u64,
    /// Потолок паузы, сек.
    pub max: u64,
    /// После скольких ошибок подряд уведомлять оператора (0 = не уведомлять).
    pub notify_after: u32,
}

impl From<&DaemonCfg> for Policy {
    fn from(c: &DaemonCfg) -> Self {
        Policy { base: c.error_backoff, max: c.error_backoff_max, notify_after: c.error_notify_after }
    }
}

impl Policy {
    /// Пауза после `count`-й ошибки подряд: base, 2·base, 4·base, … ≤ max.
    pub fn delay(&self, count: u32) -> u64 {
        let base = self.base.max(1);
        let factor = 1u64.checked_shl(count.saturating_sub(1)).unwrap_or(u64::MAX);
        base.saturating_mul(factor).min(self.max.max(base))
    }
}

/// Серия ошибок подряд в одном проекте.
#[derive(Debug, Clone)]
pub struct Streak {
    pub count: u32,
    pub task_gid: String,
    pub task_name: String,
    pub error: String,
    /// Когда случилась первая ошибка серии.
    pub since: DateTime<Local>,
    /// До какого момента проект пропускается.
    pub until: DateTime<Local>,
    /// Оператор уже уведомлён об этой серии.
    pub notified: bool,
}

/// Итог регистрации ошибки — что делать демону.
#[derive(Debug, PartialEq)]
pub struct Recorded {
    pub count: u32,
    pub delay: u64,
    pub until: DateTime<Local>,
    /// Пора уведомить оператора (ровно один раз на серию).
    pub notify: bool,
}

#[derive(Default)]
pub struct ErrorBook {
    projects: HashMap<String, Streak>,
}

impl ErrorBook {
    /// Проект сейчас на паузе после ошибки?
    pub fn paused(&self, project: &str, now: DateTime<Local>) -> bool {
        self.projects.get(project).is_some_and(|s| s.until > now)
    }

    pub fn get(&self, project: &str) -> Option<&Streak> {
        self.projects.get(project)
    }

    pub fn record(
        &mut self,
        project: &str,
        task_gid: &str,
        task_name: &str,
        error: &str,
        policy: Policy,
        now: DateTime<Local>,
    ) -> Recorded {
        let s = self.projects.entry(project.to_string()).or_insert_with(|| Streak {
            count: 0,
            task_gid: String::new(),
            task_name: String::new(),
            error: String::new(),
            since: now,
            until: now,
            notified: false,
        });
        s.count += 1;
        s.task_gid = task_gid.to_string();
        s.task_name = task_name.to_string();
        s.error = error.to_string();
        let delay = policy.delay(s.count);
        s.until = now + Duration::seconds(delay.min(i64::MAX as u64 / 1000) as i64);
        let notify = policy.notify_after > 0 && s.count >= policy.notify_after && !s.notified;
        if notify {
            s.notified = true;
        }
        Recorded { count: s.count, delay, until: s.until, notify }
    }

    /// Серия закончилась (сессия прошла или задач больше нет). Возвращает её, если была.
    pub fn clear(&mut self, project: &str) -> Option<Streak> {
        self.projects.remove(project)
    }

    /// Снимает все паузы, не обнуляя счётчики: следующая попытка — сразу, а при
    /// новой ошибке пауза продолжит расти и уведомление не продублируется.
    /// true, если было что снимать.
    pub fn retry_now(&mut self, now: DateTime<Local>) -> bool {
        let mut any = false;
        for s in self.projects.values_mut() {
            if s.until > now {
                s.until = now;
                any = true;
            }
        }
        any
    }

    /// Забывает проекты, которых больше нет среди активных (удалены или на паузе оператора).
    pub fn retain(&mut self, active: &[&str]) {
        self.projects.retain(|name, _| active.contains(&name.as_str()));
    }

    pub fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }

    /// Текущие серии для `status.json` — по имени проекта.
    pub fn problems(&self) -> Vec<Problem> {
        let mut v: Vec<Problem> = self
            .projects
            .iter()
            .map(|(name, s)| Problem {
                project: name.clone(),
                task_gid: s.task_gid.clone(),
                task_name: s.task_name.clone(),
                error: s.error.clone(),
                failures: s.count,
                since: s.since.format("%Y-%m-%d %H:%M:%S").to_string(),
                retry_at: s.until.format("%Y-%m-%d %H:%M:%S").to_string(),
            })
            .collect();
        v.sort_by(|a, b| a.project.cmp(&b.project));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Policy = Policy { base: 60, max: 3600, notify_after: 3 };

    #[test]
    fn delay_doubles_up_to_the_cap() {
        let got: Vec<u64> = (1..=9).map(|n| P.delay(n)).collect();
        assert_eq!(got, vec![60, 120, 240, 480, 960, 1920, 3600, 3600, 3600]);
        // Не переполняется на длинной серии и терпит кривой конфиг.
        assert_eq!(P.delay(500), 3600);
        assert_eq!(Policy { base: 0, max: 0, notify_after: 3 }.delay(4), 1);
        assert_eq!(Policy { base: 300, max: 60, notify_after: 3 }.delay(1), 300);
    }

    #[test]
    fn failing_project_is_skipped_while_others_run() {
        let mut book = ErrorBook::default();
        let t0 = Local::now();
        let r = book.record("owncup", "T-1", "задача", "нет доступа к state/", P, t0);
        assert_eq!((r.count, r.delay, r.notify), (1, 60, false));
        assert!(book.paused("owncup", t0 + Duration::seconds(59)));
        assert!(!book.paused("owncup", t0 + Duration::seconds(60)), "пауза истекла — пора пробовать снова");
        assert!(!book.paused("saobracaj", t0), "чужая ошибка не трогает другие проекты");
    }

    #[test]
    fn operator_is_notified_once_per_streak() {
        let mut book = ErrorBook::default();
        let mut now = Local::now();
        let mut notified = Vec::new();
        for _ in 0..6 {
            let r = book.record("owncup", "T-1", "задача", "ошибка", P, now);
            notified.push(r.notify);
            now = r.until;
        }
        assert_eq!(notified, vec![false, false, true, false, false, false]);
        let streak = book.clear("owncup").unwrap();
        assert!(streak.notified && streak.count == 6);
        // Новая серия — новое уведомление.
        assert!(!book.record("owncup", "T-1", "задача", "ошибка", P, now).notify);
        assert!(book.clear("saobracaj").is_none());
    }

    #[test]
    fn notifications_can_be_disabled() {
        let mut book = ErrorBook::default();
        let quiet = Policy { notify_after: 0, ..P };
        let now = Local::now();
        assert!((0..10).all(|_| !book.record("p", "t", "n", "e", quiet, now).notify));
    }

    #[test]
    fn retry_now_lifts_pauses_but_keeps_the_streak() {
        let mut book = ErrorBook::default();
        let now = Local::now();
        book.record("owncup", "T-1", "задача", "ошибка", P, now);
        book.record("owncup", "T-1", "задача", "ошибка", P, now);
        assert!(book.retry_now(now));
        assert!(!book.paused("owncup", now));
        assert!(!book.retry_now(now), "снимать больше нечего");
        let r = book.record("owncup", "T-1", "задача", "ошибка", P, now);
        assert_eq!((r.count, r.delay, r.notify), (3, 240, true));
    }

    #[test]
    fn retain_forgets_paused_and_removed_projects() {
        let mut book = ErrorBook::default();
        let now = Local::now();
        book.record("a", "t", "n", "e", P, now);
        book.record("b", "t", "n", "e", P, now);
        book.retain(&["b", "c"]);
        assert!(book.get("a").is_none() && book.get("b").is_some());
        let problems = book.problems();
        assert_eq!(problems.len(), 1);
        assert_eq!((problems[0].project.as_str(), problems[0].failures), ("b", 1));
    }
}
