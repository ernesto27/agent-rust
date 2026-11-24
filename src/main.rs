use std::{
    env, fs,
    io::{self, BufRead, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};

mod bash;
mod edit;
mod openai;
mod read;
mod tools;
mod types;
mod write;

use types::ChatMessage;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_MODEL: &str = "gpt-4.1";
const DEFAULT_SYSTEM_PROMPT: &str = include_str!("prompt.md");

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(
        env::args_os().nth(1).is_none(),
        "Positional arguments are not supported; run cargo run and enter messages on stdin"
    );

    let api_key = env::var("OPENAI_API_KEY")
        .context("OPENAI_API_KEY is required; set it in your environment before running agent")?;
    ensure!(
        !api_key.trim().is_empty(),
        "OPENAI_API_KEY must not be empty; set it before running agent"
    );

    let base_url = env_or_default("OPENAI_BASE_URL", DEFAULT_BASE_URL)?;
    let model = env_or_default("OPENAI_MODEL", DEFAULT_MODEL)?;

    let cwd = env::current_dir().context("Failed to get current working directory")?;
    let url = reqwest::Url::parse(&format!(
        "{}/chat/completions",
        base_url.trim_end_matches('/')
    ))
    .context("Invalid OPENAI_BASE_URL")?;
    let client = reqwest::Client::builder()
        .build()
        .context("Failed to create HTTP client")?;
    let mut history = vec![ChatMessage::text("system", system_prompt(&cwd)?)];
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut line = String::new();

    loop {
        write!(stderr, "> ").context("Failed to write input prompt")?;
        stderr.flush().context("Failed to flush input prompt")?;
        line.clear();
        if stdin.read_line(&mut line).context("Failed to read stdin")? == 0 {
            break;
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        if line.trim() == "/exit" {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }

        history.push(ChatMessage::text("user", line.clone()));
        loop {
            let message =
                openai::chat(&client, &url, &api_key, &model, &history, &mut stdout).await?;
            if message.tool_calls.is_empty() {
                history.push(message);
                break;
            }
            let mut results = Vec::with_capacity(message.tool_calls.len());
            for call in &message.tool_calls {
                let result = tools::execute(call, &cwd, &mut stderr)
                    .await
                    .with_context(|| format!("Failed to execute tool call {}", call.id))?;
                results.push(ChatMessage::tool(call.id.clone(), result));
            }
            history.push(message);
            history.extend(results);
        }
    }

    Ok(())
}

fn system_prompt(cwd: &Path) -> Result<String> {
    if let Some(prompt) = local_system_prompt(cwd)? {
        return Ok(prompt);
    }
    Ok(DEFAULT_SYSTEM_PROMPT
        .trim_end_matches('\n')
        .replace("{cwd}", &cwd.to_string_lossy()))
}

fn local_system_prompt(cwd: &Path) -> Result<Option<String>> {
    let path = cwd.join("SYSTEM_PROMPT.md");
    match fs::symlink_metadata(&path) {
        Ok(metadata) => ensure!(
            metadata.is_file(),
            "System prompt must be a regular file: {}",
            path.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect system prompt: {}", path.display()));
        }
    }
    read_system_prompt(&path)
        .map(Some)
        .with_context(|| format!("Failed to read system prompt: {}", path.display()))
}

fn read_system_prompt(path: &Path) -> Result<String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Do not follow a substituted symlink or block opening a substituted FIFO.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "System prompt is no longer a regular file"
    );
    let mut prompt = String::new();
    file.read_to_string(&mut prompt)?;
    Ok(prompt)
}

fn env_or_default(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.to_owned()),
        Err(error) => Err(error).with_context(|| format!("{name} must contain valid Unicode")),
    }
}
