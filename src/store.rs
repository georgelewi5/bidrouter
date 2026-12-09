use crate::embed::{cosine, Vector};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, Row};
use std::sync::{Mutex, RwLock};

pub struct Record {
    pub id: String,
    pub model: String,
    pub vector: Vector,
    pub in_tokens: u64,
    pub out_tokens: Option<u64>,
    pub cost_usd: f64,
    pub reported_conf: Option<f64>,
    pub outcome: Option<bool>,
}

pub struct Store {
    connection: Mutex<Connection>,
    records: RwLock<Vec<Record>>,
}

fn read_record(row: &Row<'_>) -> Result<Record> {
    let bytes: Vec<u8> = row.get(2)?;
    ensure!(bytes.len() == 2048, "invalid stored vector length");
    let mut vector = [0.0; 512];
    for (value, chunk) in vector.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *value = f32::from_le_bytes(*chunk);
        ensure!(value.is_finite(), "invalid stored vector value");
    }
    Ok(Record {
        id: row.get(0)?,
        model: row.get(1)?,
        vector,
        in_tokens: row.get(3)?,
        out_tokens: row.get(4)?,
        cost_usd: row.get(5)?,
        reported_conf: row.get(6)?,
        outcome: row.get(7)?,
    })
}

impl Store {
    pub fn open(path: &str) -> Result<Self> {
        let connection = Connection::open(path).context("cannot open attempts database")?;
        connection.execute_batch(
            "create table if not exists attempts (
            id text not null, model text not null, ts integer not null, vec blob not null,
            in_tokens integer not null, out_tokens integer, cost_usd real,
            reported_conf real, outcome integer, primary key (id, model));",
        )?;
        let mut records = Vec::new();
        {
            let mut statement = connection.prepare("select id, model, vec, in_tokens, out_tokens, coalesce(cost_usd, 0), reported_conf, outcome from attempts where outcome is not null order by rowid")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                records.push(read_record(row)?);
            }
        }
        Ok(Self { connection: Mutex::new(connection), records: RwLock::new(records) })
    }

    pub fn record(&self, record: Record) -> Result<()> {
        let connection = self.connection.lock().expect("database lock poisoned");
        let bytes: Vec<u8> = record.vector.iter().flat_map(|value| value.to_le_bytes()).collect();
        connection
            .execute(
                "insert into attempts values (?1, ?2, unixepoch(), ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    record.id,
                    record.model,
                    bytes,
                    record.in_tokens,
                    record.out_tokens,
                    record.cost_usd,
                    record.reported_conf,
                    record.outcome
                ],
            )
            .context("cannot save attempt")?;
        if record.outcome.is_some() {
            self.records.write().expect("index lock poisoned").push(record);
        }
        Ok(())
    }

    pub fn feedback(&self, id: &str, ok: bool) -> Result<bool> {
        let connection = self.connection.lock().expect("database lock poisoned");
        let mut statement = connection.prepare("select id, model, vec, in_tokens, out_tokens, coalesce(cost_usd, 0), reported_conf, outcome from attempts where id = ?1 order by rowid desc limit 1")?;
        let mut rows = statement.query([id])?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        let mut record = read_record(row)?;
        connection
            .execute("update attempts set outcome = ?1 where id = ?2 and model = ?3", params![ok, id, record.model])?;
        record.outcome = Some(ok);
        let mut records = self.records.write().expect("index lock poisoned");
        records.retain(|old| old.id != id || old.model != record.model);
        records.push(record);
        Ok(true)
    }

    pub fn neighbours(&self, model: &str, vector: &Vector, k: usize) -> Vec<(f64, bool)> {
        let records = self.records.read().expect("index lock poisoned");
        let mut neighbours: Vec<_> = records
            .iter()
            .filter(|record| record.model == model)
            .filter_map(|record| {
                record.outcome.map(|ok| (f64::from(cosine(vector, &record.vector)).clamp(-1.0, 1.0), ok))
            })
            .collect();
        neighbours.sort_by(|left, right| right.0.total_cmp(&left.0));
        neighbours.truncate(k);
        neighbours
    }

    pub fn median_output(&self, model: &str) -> Result<Option<u64>> {
        let connection = self.connection.lock().expect("database lock poisoned");
        let mut statement = connection.prepare(
            "select out_tokens from (
                select out_tokens from attempts where model = ?1 and outcome = 1 order by rowid desc limit 200
            ) where out_tokens is not null",
        )?;
        let mut tokens =
            statement.query_map([model], |row| row.get::<_, u64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        tokens.sort_unstable();
        let middle = tokens.len() / 2;
        Ok(tokens
            .get(middle)
            .map(|upper| if tokens.len() % 2 == 0 { (tokens[middle - 1] + upper) / 2 } else { *upper }))
    }

    pub fn reputation(&self, model: &str) -> (f64, Option<f64>) {
        let records = self.records.read().expect("index lock poisoned");
        let (mut actual, mut reported, mut squared, mut count) = (0.0, 0.0, 0.0, 0);
        for record in records.iter().filter(|record| record.model == model) {
            if let (Some(confidence), Some(ok)) = (record.reported_conf, record.outcome) {
                let outcome = f64::from(ok);
                actual += outcome;
                reported += confidence;
                squared += (confidence - outcome).powi(2);
                count += 1;
            }
        }
        ((actual + 1.0) / (reported + 1.0), (count > 0).then(|| squared / f64::from(count)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::embed::embed;

    #[test]
    fn persists_vectors_feedback_and_recent_successful_output_median() {
        let path = std::env::temp_dir().join(format!("bidrouter-{}.db", uuid::Uuid::new_v4()));
        let vector = embed("six times seven");
        {
            let store = Store::open(path.to_str().unwrap()).unwrap();
            for index in 0..205 {
                store
                    .record(Record {
                        id: index.to_string(),
                        model: "test".into(),
                        vector,
                        in_tokens: 1,
                        out_tokens: Some(index),
                        cost_usd: 0.0,
                        reported_conf: None,
                        outcome: Some(true),
                    })
                    .unwrap();
            }
            assert_eq!(store.median_output("test").unwrap(), Some(104));
            assert_eq!(store.median_output("unknown").unwrap(), None);
            store
                .record(Record {
                    id: "pending".into(),
                    model: "other".into(),
                    vector,
                    in_tokens: 1,
                    out_tokens: Some(999),
                    cost_usd: 0.0,
                    reported_conf: Some(0.9),
                    outcome: None,
                })
                .unwrap();
            assert!(store.neighbours("other", &vector, 20).is_empty());
        }
        let store = Store::open(path.to_str().unwrap()).unwrap();
        assert_eq!(store.neighbours("test", &vector, 20).len(), 20);
        assert!(store.feedback("pending", false).unwrap());
        assert!(!store.neighbours("other", &vector, 20)[0].1);
        assert_eq!(store.median_output("other").unwrap(), None);
        assert!(store.feedback("pending", true).unwrap());
        assert_eq!(store.median_output("other").unwrap(), Some(999));
        assert_eq!(store.neighbours("other", &vector, 20).len(), 1);
        let connection = store.connection.lock().unwrap();
        let bytes: Vec<u8> = connection.query_row("select vec from attempts limit 1", [], |row| row.get(0)).unwrap();
        assert_eq!(bytes.len(), 2048);
        assert_eq!(&bytes[..4], &vector[0].to_le_bytes());
        drop(connection);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }
}
