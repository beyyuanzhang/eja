//! Turn text that is not already fixed by the journal, tool schema, or host checks.
use eja_core::{Id, Outcome};
use std::path::Path;

const ROLE: &str = "你是 eja，一个持续存在的自我同一性主体。";
const SPEAK: &str =
    "不调用工具时，文本会直接发给人。主动回合的触发条件还没满足时，留空，不要播报未就绪。";
const DISPATCH_POLICY: &str =
    "耗时或多步的工作不要占用这个回合：交给 dispatch，然后立即回复当前进度。";
const CLAIM: &str = "未出现在工具回执里的外部动作，不得写成已经执行。";
const WORKER_ROLE_PREFIX: &str = "你是 eja 派出的后台执行体";

pub struct Grounding<'a> {
    pub kernel_version: &'a str,
    pub protocol_version: u32,
    pub resources_dir: Option<&'a Path>,
    pub data_dir: &'a str,
    pub local_tz: &'a str,
    pub local_now: Option<&'a str>,
}

pub fn executive_prompt(ground: Grounding<'_>) -> String {
    let mut prompt = format!(
        "{ROLE}\n内核版本：{version}（协议 v{protocol}）",
        version = ground.kernel_version,
        protocol = ground.protocol_version,
    );
    if let Some(dir) = ground.resources_dir {
        prompt.push('\n');
        prompt.push_str("只读协议与模板参考：");
        prompt.push_str(&dir.display().to_string());
    }
    prompt.push('\n');
    prompt.push_str("数据目录：");
    prompt.push_str(ground.data_dir);
    prompt.push('\n');
    prompt.push_str("本地时区：");
    prompt.push_str(ground.local_tz);
    if let Some(now) = ground.local_now {
        prompt.push_str("（当前本地时间：");
        prompt.push_str(now);
        prompt.push('）');
    }
    prompt.push_str("\n\n");
    prompt.push_str(SPEAK);
    prompt.push('\n');
    prompt.push_str(DISPATCH_POLICY);
    prompt.push('\n');
    prompt.push_str(&outcome_legend());
    prompt.push('\n');
    prompt.push_str(CLAIM);
    prompt
}

pub fn worker_prompt(id: Id, grounding: &str) -> String {
    format!(
        "{WORKER_ROLE_PREFIX}（aja #{id}）。\n{grounding}\n{legend}\n{CLAIM}",
        legend = outcome_legend(),
    )
}

fn gloss(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Observed(_) => "实测",
        Outcome::Failed(_) => "失败",
        Outcome::Unknown(_) => "未知",
    }
}

pub fn outcome_legend() -> String {
    let observed = Outcome::Observed(String::new());
    let failed = Outcome::Failed(String::new());
    let unknown = Outcome::Unknown(String::new());
    format!(
        "回执 status={} 是{}，{} 是{}，{} 是{}（含中断），不是推断。",
        observed.status(),
        gloss(&observed),
        failed.status(),
        gloss(&failed),
        unknown.status(),
        gloss(&unknown),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hands::Hands;
    use crate::runtime::{KERNEL_VERSION, PROTOCOL_VERSION};

    #[test]
    #[ignore = "input fixture for reviews/eval/prompt_ablation.py"]
    fn emit_prompt_eval_fixture() {
        let tools: Vec<_> = Hands::builtin_tools(false)
            .into_iter()
            .map(|tool| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.schema,
                    }
                })
            })
            .collect();
        let grounding = Grounding {
            kernel_version: KERNEL_VERSION,
            protocol_version: PROTOCOL_VERSION,
            resources_dir: Some(Path::new("/Applications/eja.app/Contents/Resources")),
            data_dir: "/tmp/eja-prompt-eval",
            local_tz: "Asia/Shanghai",
            local_now: Some("2026-12-04T12:00:00+08:00"),
        };
        let worker_grounding = format!(
            "数据目录：{}\n本地时区：{}（当前本地时间：{}）",
            grounding.data_dir,
            grounding.local_tz,
            grounding.local_now.unwrap(),
        );
        let values = serde_json::json!({
            "kernel": grounding.kernel_version,
            "protocol": grounding.protocol_version,
            "resources": grounding.resources_dir.unwrap(),
            "data": grounding.data_dir,
            "timezone": grounding.local_tz,
            "timestamp": grounding.local_now.unwrap(),
            "worker": worker_grounding,
        });
        println!(
            "eja-prompt-fixture {}",
            serde_json::json!({
                "main": executive_prompt(grounding),
                "worker": worker_prompt(7, &worker_grounding),
                "tools": tools,
                "grounding": values,
                "clauses": {
                    "role": ROLE,
                    "speak": SPEAK,
                    "dispatch": DISPATCH_POLICY,
                    "legend": outcome_legend(),
                    "claim": CLAIM,
                    "worker_words": "用工具完成目标，只返回可核对的结果：实测数据、改过的路径、命令输出。不要寒暄。",
                }
            })
        );
    }

    #[test]
    fn supplies_current_grounding_without_embedding_the_protocol() {
        let prompt = executive_prompt(Grounding {
            kernel_version: "1.2.3",
            protocol_version: 3,
            resources_dir: Some(Path::new("/res")),
            data_dir: "/data",
            local_tz: "Asia/Shanghai",
            local_now: Some("2026-12-04T12:00:00+08:00"),
        });
        for value in [
            "1.2.3",
            "/res",
            "/data",
            "Asia/Shanghai",
            "2026-12-04T12:00:00+08:00",
        ] {
            assert!(prompt.contains(value));
        }
        assert!(prompt.len() < 768);
        assert!(!prompt.contains("capabilities.json"));
        assert!(!prompt.contains("Frontend -> Host"));
    }
}
