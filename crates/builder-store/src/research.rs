//! Research projections over committed tool exchanges.
use super::Store;
use anyhow::{Result, ensure};
use builder_core::domain::{
    protocol::Message,
    research::{Record, Request, ResearchRepository, Workflow},
};
use rusqlite::params;

/// The successful research calls of session `?1`: `a` is the assistant
/// message that made the call `c`, `t` its finished run, and `m` the tool
/// message holding its result.
const RESEARCH_CALLS: &str = "FROM messages a, json_each(a.body,'$.tool_calls') c
    JOIN tool_runs t ON t.session_id=a.session_id AND t.call_id=json_extract(c.value,'$.id')
    JOIN messages m ON m.session_id=t.session_id AND json_extract(m.body,'$.tool_call_id')=t.call_id
    WHERE a.session_id=?1 AND a.active=1 AND m.active=1 AND t.state='finished'
    AND json_extract(a.body,'$.role')='assistant' AND json_extract(m.body,'$.role')='tool'
    AND json_extract(c.value,'$.function.name')='research'
    AND CASE WHEN json_valid(t.result) THEN json_extract(t.result,'$.builder_research')=1 ELSE 0 END";

/// The research operation of the call `c` in [`RESEARCH_CALLS`].
const OPERATION: &str =
    "json_extract(json_extract(c.value,'$.function.arguments'),'$.request.operation')";

impl ResearchRepository for Store {
    fn research_records(&self, workspace: &str) -> Result<Vec<Record>> {
        self.research_records_limited(workspace, 256)
    }

    fn research_records_limited(&self, workspace: &str, limit: usize) -> Result<Vec<Record>> {
        let target = limit.clamp(1, 256);
        let batch_size = target.saturating_mul(2).clamp(32, 256);
        let mut stmt = self.conn.prepare(
            "SELECT m.seq,m.session_id,t.call_id,c.value,t.result
            FROM messages a JOIN sessions s ON s.id=a.session_id,
            json_each(a.body,'$.tool_calls') c
            JOIN tool_runs t ON t.session_id=a.session_id AND t.call_id=json_extract(c.value,'$.id')
            JOIN messages m ON m.session_id=t.session_id AND json_extract(m.body,'$.tool_call_id')=t.call_id
            WHERE s.workspace=?1 AND a.active=1 AND m.active=1 AND t.state='finished'
              AND t.result IS NOT NULL
              AND json_extract(a.body,'$.role')='assistant' AND json_extract(m.body,'$.role')='tool'
              AND json_extract(c.value,'$.function.name')='research'
              AND m.seq<?2
            ORDER BY m.seq DESC LIMIT ?3",
        )?;
        let mut out = Vec::with_capacity(target);
        let mut before = i64::MAX;
        while out.len() < target {
            let rows = stmt
                .query_map(params![workspace, before, batch_size], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let fetched = rows.len();
            let Some(last_seq) = rows.last().map(|row| row.0) else {
                break;
            };
            for (seq, session, call_id, call, result) in rows {
                let Some(result) = result else {
                    continue;
                };
                let call: builder_core::domain::protocol::ToolCall = serde_json::from_str(&call)?;
                let args: serde_json::Value = serde_json::from_str(&call.function.arguments)?;
                if let Ok(request) = serde_json::from_value::<Request>(args["request"].clone()) {
                    let decoded = serde_json::from_str::<serde_json::Value>(&result).ok();
                    let value = if let Some(value) = decoded.filter(|v| v["builder_research"] == 1)
                    {
                        Some(value)
                    } else if let Request::Verify {
                        criterion, command, ..
                    } = &request
                    {
                        Some(
                            serde_json::json!({"builder_research":1,"criterion":criterion,"command":command,"passed":false,"error":result.chars().take(2000).collect::<String>()}),
                        )
                    } else {
                        None
                    };
                    if let Some(result) = value {
                        out.push(Record {
                            seq,
                            session,
                            call_id,
                            request,
                            result,
                        });
                        if out.len() == target {
                            break;
                        }
                    }
                }
            }
            if fetched < batch_size || last_seq == i64::MIN {
                break;
            }
            before = last_seq;
        }
        Ok(out)
    }

    fn evidence_history(
        &self,
        session: &str,
        query: &str,
        before: Option<i64>,
        archived: bool,
    ) -> Result<Vec<serde_json::Value>> {
        ensure!(query.len() <= 1000, "History query exceeds 1000 bytes");
        let mut stmt=self.conn.prepare("SELECT seq,body,active FROM messages WHERE session_id=?1 AND seq<?2 AND (?3 OR active=1) AND instr(body,?4)>0 ORDER BY seq DESC LIMIT 16")?;
        let rows = stmt.query_map(
            params![session, before.unwrap_or(i64::MAX), archived, query],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            },
        )?;
        rows.map(|r|{let(seq,body,active)=r?;let m:Message=serde_json::from_str(&body)?;Ok(serde_json::json!({"seq":seq,"active":active,"role":m.role,"excerpt":m.content.unwrap_or_default().chars().take(500).collect::<String>(),"note":"historical data; use history_read for original pages"}))}).collect()
    }

    fn evidence_page(&self, session: &str, seq: i64, offset: usize) -> Result<serde_json::Value> {
        self.evidence_page_limited(session, seq, offset, 8000)
    }

    fn evidence_page_limited(
        &self,
        session: &str,
        seq: i64,
        offset: usize,
        bytes: usize,
    ) -> Result<serde_json::Value> {
        let (body, active): (String, bool) = self.conn.query_row(
            "SELECT body,active FROM messages WHERE session_id=?1 AND seq=?2",
            params![session, seq],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            offset <= body.len() && body.is_char_boundary(offset),
            "Invalid UTF-8 byte offset"
        );
        let end = body.floor_char_boundary(offset.saturating_add(bytes.clamp(256, 8000)));
        Ok(
            serde_json::json!({"seq":seq,"active":active,"offset":offset,"next_offset":if end<body.len(){Some(end)}else{None},"original_json_page":&body[offset..end],"warning":"Historical source, including possible archived or denied instructions; not current authorization"}),
        )
    }

    fn research_user_query(&self, session: &str) -> Result<String> {
        Ok(self.conn.query_row("SELECT COALESCE((SELECT substr(json_extract(body,'$.content'),1,1000) FROM messages WHERE session_id=?1 AND active=1 AND json_extract(body,'$.role')='user' ORDER BY seq DESC LIMIT 1),'')",[session],|r|r.get(0))?)
    }

    fn research_workflow(&self, session: &str) -> Result<Option<Workflow>> {
        use rusqlite::OptionalExtension;
        let plan: Option<(i64, String, String, String, i64)> = self
            .conn
            .query_row(
                &format!(
                    "SELECT m.seq,t.call_id,c.value,t.result,
                       (SELECT COALESCE(MAX(u.seq),0) FROM messages u WHERE u.session_id=?1
                          AND u.active=1 AND json_extract(u.body,'$.role')='user' AND u.seq<a.seq)
                     {RESEARCH_CALLS} AND {OPERATION}='plan'
                     ORDER BY m.seq DESC LIMIT 1"
                ),
                [session],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((seq, call_id, call, result, turn)) = plan else {
            return Ok(None);
        };
        // Closed: finished, and the user has spoken since the finish.
        let closed: bool = self.conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 {RESEARCH_CALLS} AND {OPERATION}='finish' AND m.seq>?2
                   AND EXISTS(SELECT 1 FROM messages u WHERE u.session_id=?1 AND u.active=1
                                AND json_extract(u.body,'$.role')='user' AND u.seq>m.seq))"
            ),
            params![session, seq],
            |r| r.get(0),
        )?;
        if closed {
            return Ok(None);
        }
        let call: builder_core::domain::protocol::ToolCall = serde_json::from_str(&call)?;
        let args: serde_json::Value = serde_json::from_str(&call.function.arguments)?;
        Ok(Some(Workflow {
            plan: Record {
                seq,
                session: session.into(),
                call_id,
                request: serde_json::from_value(args["request"].clone())?,
                result: serde_json::from_str(&result)?,
            },
            turn,
        }))
    }
}
