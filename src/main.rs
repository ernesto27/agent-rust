use std::{
    env, fs,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::Path,
    process::{Command, Stdio},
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
    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut line = String::new();

    loop {
        if interactive {
            write!(stderr, "{}", terminal_prompt(&cwd))
        } else {
            write!(stderr, "> ")
        }
        .context("Failed to write input prompt")?;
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

fn terminal_prompt(cwd: &Path) -> String {
    let mut prompt = single_line(&cwd.to_string_lossy());
    if let Ok(output) = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        && output.status.success()
    {
        let branch = String::from_utf8_lossy(&output.stdout);
        let branch = branch.trim_end_matches(['\r', '\n']);
        if !branch.is_empty() {
            prompt.push_str(" (");
            prompt.push_str(&single_line(branch));
            prompt.push(')');
        }
    }
    prompt.push_str(" > ");
    prompt
}

fn single_line(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

fn system_prompt(cwd: &Path) -> Result<String> {
    let mut prompt = match local_system_prompt(cwd)? {
        Some(prompt) => prompt,
        None => DEFAULT_SYSTEM_PROMPT
            .trim_end_matches('\n')
            .replace("{cwd}", &cwd.to_string_lossy()),
    };
    let instructions = project_instructions(cwd)?;
    if let Some(instructions) = &instructions
        && !instructions.is_empty()
    {
        prompt.push_str("\n\nProject instructions:\n\n");
        prompt.push_str(&instructions.join("\n\n"));
    }
    let date = time::OffsetDateTime::now_utc().date();
    let git = if instructions.is_some() { "yes" } else { "no" };
    prompt.push_str(&format!(
        "\n\nEnvironment:\nCWD: {}\nOS: {}\nDate (UTC): {date}\nGit checkout: {git}",
        cwd.display(),
        env::consts::OS,
    ));
    Ok(prompt)
}

// None means there was no checkout; Some may contain no AGENTS.md files.
fn project_instructions(cwd: &Path) -> Result<Option<Vec<String>>> {
    let mut directories = Vec::new();
    for dir in cwd.ancestors() {
        directories.push(dir);
        // A checkout has a .git directory; worktrees and submodules use a .git file.
        let marker = dir.join(".git");
        let is_checkout = match fs::metadata(&marker) {
            Ok(metadata) => metadata.is_dir() || metadata.is_file(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to inspect Git marker: {}", marker.display())
                });
            }
        };
        if is_checkout {
            let mut instructions = Vec::new();
            for dir in directories.into_iter().rev() {
                let path = dir.join("AGENTS.md");
                match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_file() => {
                        instructions.push(read_system_prompt(&path).with_context(|| {
                            format!("Failed to read project instructions: {}", path.display())
                        })?)
                    }
                    Ok(_) => (),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("Failed to inspect project instructions: {}", path.display())
                        });
                    }
                }
            }
            return Ok(Some(instructions));
        }
    }
    Ok(None)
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
