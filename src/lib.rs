use clap::ValueEnum;
use serde::Deserialize;
#[derive(Clone, ValueEnum)]
pub enum ChangeType {
    /// New features
    #[value(name = "added", alias = "a")]
    Added,
    /// Changes in existing functionality
    #[value(name = "changed", alias = "c")]
    Changed,
    /// Soon-to-be removed features
    #[value(name = "deprecated", alias = "d")]
    Deprecated,
    /// Removed features
    #[value(name = "removed", alias = "r")]
    Removed,
    /// Bug fixes
    #[value(name = "fixed", alias = "f")]
    Fixed,
    /// Security fixes
    #[value(name = "security", alias = "s")]
    Security,
}

impl ToString for ChangeType {
    fn to_string(&self) -> String {
        match self {
            ChangeType::Added => "added".to_string(),
            ChangeType::Changed => "changed".to_string(),
            ChangeType::Deprecated => "deprecated".to_string(),
            ChangeType::Removed => "removed".to_string(),
            ChangeType::Fixed => "fixed".to_string(),
            ChangeType::Security => "security".to_string(),
        }
    }
}

use chrono::Local;
use colored::Colorize;
use git2::Repository;
use indexmap::IndexMap;
use parse_changelog::{Parser, Release};
use similar::{ChangeTag, TextDiff};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::path::Path;
use std::process::Command;

pub struct Changelog {
    path: Box<Path>,
}

#[cfg(test)]
thread_local! {
    static TEST_GITHUB_REPO: std::cell::RefCell<Option<(String, String)>> = std::cell::RefCell::new(None);
}

#[cfg(test)]
pub fn set_test_github_repo(owner: Option<String>, repo: Option<String>) {
    TEST_GITHUB_REPO.with(|cell| {
        *cell.borrow_mut() = owner.zip(repo);
    });
}

/// Information about a PR associated with a commit
#[derive(Debug, Clone)]
pub struct PrCredit {
    pub number: u64,
    pub url: String,
    pub author: String,
}

/// Response from GitHub API for PR lookup
#[derive(Debug, Deserialize)]
struct GitHubPullRequest {
    number: u64,
    html_url: String,
    user: GitHubUser,
}

#[derive(Debug, Deserialize)]
struct GitHubUser {
    login: String,
}

/// Get a GitHub token from environment variables or `gh auth token`
fn get_github_token() -> Option<String> {
    // Try GH_TOKEN first (GitHub CLI convention)
    if let Ok(token) = std::env::var("GH_TOKEN") {
        if !token.is_empty() {
            return Some(token);
        }
    }

    // Try GITHUB_TOKEN (common convention)
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        if !token.is_empty() {
            return Some(token);
        }
    }

    // Fall back to `gh auth token`
    if let Ok(output) = Command::new("gh").args(["auth", "token"]).output() {
        if output.status.success() {
            let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }

    None
}

/// Look up the PR associated with a commit via GitHub API.
/// `Ok(None)` means GitHub knows of no PR for the commit; a failed request is an error.
fn lookup_pr_for_commit(owner: &str, repo: &str, commit_sha: &str) -> io::Result<Option<PrCredit>> {
    let url = format!(
        "https://api.github.com/repos/{}/{}/commits/{}/pulls",
        owner, repo, commit_sha
    );

    let client = reqwest::blocking::Client::new();
    let mut request = client
        .get(&url)
        .header("Accept", "application/vnd.github.v3+json")
        .header("User-Agent", "changelog-cli");

    // Use GitHub token if available for authentication
    if let Some(token) = get_github_token() {
        request = request.header("Authorization", format!("token {}", token));
    }

    let response = request.send().map_err(|e| {
        io::Error::other(format!(
            "Failed to look up the PR for commit {commit_sha} in {owner}/{repo}: {e}"
        ))
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(io::Error::other(format!(
            "Failed to look up the PR for commit {commit_sha} in {owner}/{repo}: GitHub returned {status}"
        )));
    }

    let prs: Vec<GitHubPullRequest> = response.json().map_err(|e| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("Failed to read GitHub's PR list for commit {commit_sha}: {e}"),
        )
    })?;

    // Return the first (most recent) PR if any exist
    Ok(prs.into_iter().next().map(|pr| PrCredit {
        number: pr.number,
        url: pr.html_url,
        author: pr.user.login,
    }))
}

/// The PR credit for `--attribute-pr`. Attribution was asked for, so failing to
/// find the repository or the PR is an error rather than an entry without credit.
fn pr_credit_for_commit(commit_sha: &str) -> io::Result<PrCredit> {
    let (owner, repo) = infer_github_repo().ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            "Could not determine the GitHub repository from the \"origin\" remote of the git repository here, which --attribute-pr needs",
        )
    })?;
    lookup_pr_for_commit(&owner, &repo, commit_sha)?.ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            format!(
                "No pull request in {owner}/{repo} contains commit {commit_sha}; leave out --attribute-pr for commits without one"
            ),
        )
    })
}

fn normalize_github_username(username: &str) -> String {
    username.trim().trim_start_matches('@').to_lowercase()
}

fn normalize_excluded_users(exclude_users: &[String]) -> HashSet<String> {
    exclude_users
        .iter()
        .map(|user| normalize_github_username(user))
        .filter(|user| !user.is_empty())
        .collect()
}

fn format_description_with_pr_credit(
    description: &str,
    credit: &PrCredit,
    excluded_users: &HashSet<String>,
) -> String {
    if excluded_users.contains(&normalize_github_username(&credit.author)) {
        description.to_string()
    } else {
        format!(
            "{} ([#{}]({}); thanks @{})",
            description, credit.number, credit.url, credit.author
        )
    }
}

fn infer_github_repo() -> Option<(String, String)> {
    #[cfg(test)]
    {
        // In tests, return the mock value if set
        if let Some(repo) = TEST_GITHUB_REPO.with(|cell| cell.borrow().clone()) {
            return Some(repo);
        }
    }

    // Production code path
    if let Ok(repo) = Repository::discover(".") {
        if let Ok(remote) = repo.find_remote("origin") {
            if let Some(url) = remote.url() {
                // Handle both HTTPS and SSH GitHub URLs
                let parts = if url.starts_with("git@github.com:") {
                    url.trim_start_matches("git@github.com:")
                        .trim_end_matches(".git")
                        .split('/')
                        .collect::<Vec<_>>()
                } else if url.contains("github.com") {
                    url.split("github.com/")
                        .nth(1)?
                        .trim_end_matches(".git")
                        .split('/')
                        .collect::<Vec<_>>()
                } else {
                    return None;
                };

                if parts.len() >= 2 {
                    return Some((parts[0].to_string(), parts[1].to_string()));
                }
            }
        }
    }
    None
}

const EDITOR_TEMPLATE: &str = r#"{commits}

# Review commits and add them to the changelog
# Lines starting with '#' will be ignored
# Prefix each commit with one of:
#   added (a), changed (c), deprecated (d), removed (r), fixed (f), security (s)
# You can also edit the commit message - it will be used as the changelog entry
#
# Example:
# added 1234567 Add new feature
# changed 89abcde Update existing functionality
"#;

impl Changelog {
    fn show_diff(
        &self,
        version: Option<&str>,
        old_content: &str,
        new_content: &str,
    ) -> io::Result<()> {
        // Get the old version content
        let parser = Parser::new();
        let old_changelog = parser
            .parse(old_content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        let new_changelog = parser
            .parse(new_content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        let version_key = version.unwrap_or("Unreleased");

        let old_version = old_changelog
            .get(version_key)
            .map(|r| format!("## {}\n\n{}\n", r.title, r.notes.trim()))
            .unwrap_or_default();

        let new_version = new_changelog
            .get(version_key)
            .map(|r| format!("## {}\n\n{}\n", r.title, r.notes.trim()))
            .unwrap_or_default();

        let diff = TextDiff::from_lines(&old_version, &new_version);

        for change in diff.iter_all_changes() {
            match change.tag() {
                ChangeTag::Delete => {
                    print!("{}", format!("-{}", change).red());
                }
                ChangeTag::Insert => {
                    print!("{}", format!("+{}", change).green());
                }
                ChangeTag::Equal => {
                    print!(" {}", change);
                }
            }
        }
        Ok(())
    }
    fn get_editor() -> io::Result<String> {
        // Try VISUAL, then EDITOR, then fall back to vi/vim/nano
        if let Ok(editor) = std::env::var("VISUAL") {
            return Ok(editor);
        }
        if let Ok(editor) = std::env::var("EDITOR") {
            return Ok(editor);
        }
        for editor in &["vim", "vi", "nano"] {
            if Command::new(editor).arg("--version").output().is_ok() {
                return Ok(editor.to_string());
            }
        }
        Err(io::Error::new(ErrorKind::NotFound, "No editor found"))
    }
    pub fn new() -> Self {
        Changelog {
            path: Path::new("CHANGELOG.md").into(),
        }
    }

    pub fn init(&self) -> io::Result<()> {
        if self.path.exists() {
            eprintln!("CHANGELOG.md already exists");
            return Ok(());
        }

        // Parse empty changelog to get default structure
        let parser = Parser::new();
        let changelog = parser
            .parse("# Changelog\n## Unreleased")
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        // Format and write the changelog
        let content = changelog_to_markdown(&changelog, "# Changelog\n\n", None);
        fs::write(&self.path, content)?;
        println!("Created CHANGELOG.md");
        Ok(())
    }

    pub fn add(
        &self,
        description: &str,
        r#type: &ChangeType,
        version: Option<&str>,
        commit: Option<&str>,
        exclude_users: &[String],
        show_diff: bool,
    ) -> io::Result<()> {
        if !self.path.exists() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "CHANGELOG.md does not exist. Run 'changelog init' first.",
            ));
        }

        let excluded_users = normalize_excluded_users(exclude_users);

        // Build the final description, potentially with PR credit
        let final_description = match commit {
            Some(commit_sha) => {
                let credit = pr_credit_for_commit(commit_sha)?;
                format_description_with_pr_credit(description, &credit, &excluded_users)
            }
            None => description.to_string(),
        };

        let content = fs::read_to_string(&self.path)?;
        let parser = Parser::new();
        let mut changelog = parser
            .parse(&content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        // Determine which version to add to
        let version_key = version.unwrap_or("Unreleased");

        // Create or get the version entry
        if !changelog.contains_key(version_key) {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!("Version {} not found in changelog", version_key),
            ));
        }

        // Get the release entry
        let release = changelog.get_mut(version_key).unwrap();

        // Find the appropriate section
        let section = r#type.to_string();

        // Add the entry to the appropriate section
        let section_marker = format!("### {}", section[..1].to_uppercase() + &section[1..]);
        let mut lines: Vec<String> = release.notes.lines().map(String::from).collect();

        if let Some(section_idx) = lines.iter().position(|line| line.trim() == section_marker) {
            // Existing section found - insert entry
            let mut insert_idx = section_idx + 1;
            while insert_idx < lines.len() {
                let line = lines[insert_idx].trim();
                if line.is_empty() {
                    insert_idx += 1;
                } else if line.starts_with('-') {
                    // This is a list item, advance past it and any continuation lines
                    insert_idx += 1;
                    // Skip any continuation lines (indented lines that are part of this list item)
                    while insert_idx < lines.len() {
                        let next_line = &lines[insert_idx];
                        // If the line starts with whitespace and isn't a new list item or section,
                        // it's a continuation of the previous list item
                        if next_line.starts_with("  ")
                            && !next_line.trim().starts_with('-')
                            && !next_line.trim().starts_with("### ")
                        {
                            insert_idx += 1;
                        } else {
                            break;
                        }
                    }
                } else {
                    // Not a list item or empty line, we've reached the end of the section
                    break;
                }
            }
            // Remove any extra blank lines before insertion
            while insert_idx > section_idx + 1 && lines[insert_idx - 1].trim().is_empty() {
                lines.remove(insert_idx - 1);
                insert_idx -= 1;
            }
            lines.insert(insert_idx, format!("- {}\n", final_description));
        } else {
            // Section doesn't exist - create it
            // Find where to insert the new section
            let mut insert_idx = 0;

            // Skip past the version header
            while insert_idx < lines.len() && !lines[insert_idx].starts_with("### ") {
                insert_idx += 1;
            }

            // Insert the new section
            lines.insert(insert_idx, section_marker);
            lines.insert(insert_idx + 1, String::new());
            lines.insert(insert_idx + 2, format!("- {}", final_description));
            lines.insert(insert_idx + 3, String::new());
        }

        let notes = lines.join("\n");
        release.notes = Box::leak(notes.into_boxed_str());

        // Get old content for diff
        let old_content = fs::read_to_string(&self.path)?;

        // Generate new content
        let new_content = changelog_to_markdown(&changelog, &old_content, None);
        ensure_no_content_lost(
            &changelog,
            &old_content,
            &new_content,
            github_links_enabled(),
        )?;

        // Write new content
        fs::write(&self.path, &new_content)?;

        if show_diff {
            self.show_diff(version, &old_content, &new_content)?;
        }

        Ok(())
    }

    pub fn fmt(&self) -> io::Result<()> {
        if !self.path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "CHANGELOG.md does not exist. Run 'changelog init' first.",
            ));
        }

        let content = fs::read_to_string(&self.path)?;
        let parser = Parser::new();
        let parsed = parser
            .parse(&content)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let formatted = changelog_to_markdown(&parsed, &content, None);
        ensure_no_content_lost(&parsed, &content, &formatted, github_links_enabled())?;
        fs::write(&self.path, formatted)?;
        println!("Formatted CHANGELOG.md");
        Ok(())
    }

    fn get_next_version(&self, latest_version: &str, change_type: &str) -> io::Result<String> {
        let version = semver::Version::parse(latest_version)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        let new_version = match change_type.to_lowercase().as_str() {
            "major" => semver::Version::new(version.major + 1, 0, 0),
            "minor" => semver::Version::new(version.major, version.minor + 1, 0),
            "patch" => semver::Version::new(version.major, version.minor, version.patch + 1),
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "Change type must be one of: major, minor, patch",
                ))
            }
        };

        Ok(new_version.to_string())
    }

    pub fn release(&self, version_or_type: &str, date: Option<&str>) -> io::Result<()> {
        if !self.path.exists() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "CHANGELOG.md does not exist. Run 'changelog init' first.",
            ));
        }

        // Determine the version to release
        let version_str = if ["major", "minor", "patch"]
            .contains(&version_or_type.to_lowercase().as_str())
        {
            // Get the latest version and increment it
            let content = fs::read_to_string(&self.path)?;
            let parser = Parser::new();
            let changelog = parser
                .parse(&content)
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

            let latest_version = changelog
                .keys()
                .filter(|&k| *k != "Unreleased")
                .next()
                .and_then(|v| v.split_whitespace().next())
                .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "No previous version found"))?;

            self.get_next_version(latest_version, version_or_type)?
        } else {
            // Validate the provided version is a valid semver
            semver::Version::parse(version_or_type).map_err(|_| {
                io::Error::new(
                    ErrorKind::InvalidInput,
                    "Version must be a valid semver or one of: major, minor, patch",
                )
            })?;
            version_or_type.to_string()
        };

        let date = match date {
            Some(d) => d.to_string(),
            None => Local::now().format("%Y-%m-%d").to_string(),
        };
        let content = fs::read_to_string(&self.path)?;
        let new_content = release_content(&content, &version_str, &date)?;
        fs::write(&self.path, new_content)?;
        println!("Released version {}", version_str);
        Ok(())
    }

    pub fn version_latest(&self) -> io::Result<()> {
        if !self.path.exists() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "CHANGELOG.md does not exist. Run 'changelog init' first.",
            ));
        }

        let content = fs::read_to_string(&self.path)?;
        let parser = Parser::new();
        let changelog = parser
            .parse(&content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        // Find first non-Unreleased version
        if let Some(version) = changelog.keys().filter(|&k| *k != "Unreleased").next() {
            // Take first part (the version) before any date
            let version_only = version.split_whitespace().next().unwrap_or("");
            println!("{}", version_only);
            Ok(())
        } else {
            Err(io::Error::new(
                ErrorKind::NotFound,
                "No released versions found",
            ))
        }
    }

    pub fn version_show(&self, version: &str) -> io::Result<()> {
        if !self.path.exists() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "CHANGELOG.md does not exist. Run 'changelog init' first.",
            ));
        }

        let content = fs::read_to_string(&self.path)?;
        let parser = Parser::new();
        let changelog = parser
            .parse(&content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        // Handle special cases
        let version_to_show = match version.to_lowercase().as_str() {
            "latest" => changelog
                .keys()
                .filter(|&k| *k != "Unreleased")
                .next()
                .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "No released versions found"))?,
            "unreleased" => "Unreleased",
            _ => version,
        };

        // Find the requested version
        if let Some(release) = changelog.get(version_to_show) {
            println!("## {}", release.title);
            println!("\n{}", release.notes.trim());
            Ok(())
        } else {
            Err(io::Error::new(
                ErrorKind::NotFound,
                format!("Version {} not found", version),
            ))
        }
    }

    pub fn version_list(&self) -> io::Result<()> {
        if !self.path.exists() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "CHANGELOG.md does not exist. Run 'changelog init' first.",
            ));
        }

        let content = fs::read_to_string(&self.path)?;
        let parser = Parser::new();
        let changelog = parser
            .parse(&content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        // Print all non-Unreleased versions
        for version in changelog.keys().filter(|&k| *k != "Unreleased") {
            // Take first part (the version) before any date
            let version_only = version.split_whitespace().next().unwrap_or("");
            println!("{}", version_only);
        }
        Ok(())
    }

    pub fn range(&self, version: Option<&str>) -> io::Result<()> {
        // Validate version format if provided
        if let Some(v) = version {
            if v.starts_with('v') {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "Version should not start with 'v' prefix. Use semantic version format (e.g. '1.0.0')",
                ));
            }
        }

        if !self.path.exists() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "CHANGELOG.md does not exist. Run 'changelog init' first.",
            ));
        }

        let content = fs::read_to_string(&self.path)?;
        let parser = Parser::new();
        let changelog = parser
            .parse(&content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        // Get the revision range
        let end = match version {
            Some(v) => format!("v{}", v),
            None => "HEAD".to_string(),
        };

        // Find the previous version
        let start = if let Some(version) = version {
            // For a specific version, find the version after it in changelog
            changelog
                .keys()
                .filter(|&k| *k != "Unreleased")
                .skip_while(|&v| *v != version)
                .nth(1) // Get the next version after the specified one
                .map(|v| format!("v{}", v))
        } else {
            // For HEAD, use the most recent version from changelog
            changelog
                .keys()
                .filter(|&k| *k != "Unreleased")
                .next()
                .map(|v| format!("v{}", v))
        };

        match start {
            Some(start) => println!("{}...{}", start, end),
            None => println!("{}", end),
        };

        Ok(())
    }

    pub fn review(&self, version: Option<&str>) -> io::Result<()> {
        // Find git repository
        let repo = Repository::discover(".").map_err(|e| {
            io::Error::new(
                ErrorKind::NotFound,
                format!("Git repository not found: {}", e),
            )
        })?;

        // Get the content to determine the revision range
        let content = fs::read_to_string(&self.path)?;
        let parser = Parser::new();
        let changelog = parser
            .parse(&content)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;

        // Get the revision range
        let end = match version {
            Some(v) => format!("v{}", v),
            None => "HEAD".to_string(),
        };

        // Find the previous version
        let start = if let Some(version) = version {
            // For a specific version, find the version after it in changelog
            changelog
                .keys()
                .filter(|&k| *k != "Unreleased")
                .skip_while(|&v| *v != version)
                .nth(1) // Get the next version after the specified one
                .map(|v| format!("v{}", v))
        } else {
            // For HEAD, use the most recent version from changelog
            changelog
                .keys()
                .filter(|&k| *k != "Unreleased")
                .next()
                .map(|v| format!("v{}", v))
        };

        // Get commits in the range
        let mut revwalk = repo
            .revwalk()
            .map_err(|e| io::Error::new(ErrorKind::Other, e))?;

        // Push the end commit
        if end == "HEAD" {
            revwalk
                .push_head()
                .map_err(|e| io::Error::new(ErrorKind::Other, e))?;
        } else {
            let obj = repo
                .revparse_single(&end)
                .map_err(|e| io::Error::new(ErrorKind::Other, e))?;
            revwalk
                .push(obj.id())
                .map_err(|e| io::Error::new(ErrorKind::Other, e))?;
        }

        // Hide the start commit if it exists
        if let Some(start) = start {
            if let Ok(obj) = repo.revparse_single(&start) {
                revwalk
                    .hide(obj.id())
                    .map_err(|e| io::Error::new(ErrorKind::Other, e))?;
            }
        }

        // Collect commits for selection
        let mut commit_list = Vec::new();
        for oid in revwalk {
            let oid = oid.map_err(|e| io::Error::new(ErrorKind::Other, e))?;
            let commit = repo
                .find_commit(oid)
                .map_err(|e| io::Error::new(ErrorKind::Other, e))?;

            let short_id = commit.id().to_string()[..7].to_string();
            let message = commit
                .message()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .trim();
            commit_list.push((short_id, message.to_string()));
        }

        // Parse conventional commits and pre-select feat/fix
        let mut defaults = vec![false; commit_list.len()];
        for (idx, (_id, msg)) in commit_list.iter().enumerate() {
            if let Ok(conv_commit) = git_conventional::Commit::parse(msg) {
                if conv_commit.type_().to_string() == "feat"
                    || conv_commit.type_().to_string() == "fix"
                {
                    defaults[idx] = true;
                }
            }
        }

        // Let user select commits
        let selections = dialoguer::MultiSelect::new()
            .with_prompt("Select commits to include in changelog (press 'a' to select all)")
            .items(
                &commit_list
                    .iter()
                    .map(|(id, msg)| format!("{} {}", id, msg))
                    .collect::<Vec<_>>(),
            )
            .report(false)
            .defaults(&defaults)
            .interact()
            .map_err(|e| io::Error::new(ErrorKind::Other, e))?;

        if selections.is_empty() {
            return Ok(());
        }

        // Build commit list for editor using only selected commits
        let mut commits = String::new();
        for &idx in selections.iter() {
            let (short_id, message) = &commit_list[idx];
            // Parse commit message to determine type
            let (type_code, display_message) =
                if let Ok(conv_commit) = git_conventional::Commit::parse(message) {
                    let type_str = match conv_commit.type_().to_string().as_str() {
                        "feat" => "added",
                        "fix" => "fixed",
                        _ => "changed",
                    };
                    // Remove the type prefix from conventional commits
                    let msg = conv_commit.description().to_string();
                    (type_str, msg)
                } else {
                    ("changed", message.to_string()) // default to changed for non-conventional commits
                };
            commits.push_str(&format!("{} {} {}\n", type_code, short_id, display_message));
        }

        // Create temporary directory and file with git-rebase-todo name for proper editor highlighting
        let temp_dir = tempfile::Builder::new().prefix("rebase-merge").tempdir()?;
        let temp_path = temp_dir.path().join("git-rebase-todo");
        let mut temp = std::fs::File::create(&temp_path)?;
        let template = EDITOR_TEMPLATE.replace("{commits}", &commits);
        temp.write_all(template.as_bytes())?;
        temp.flush()?;

        // Open editor
        let editor = Self::get_editor()?;
        let status = Command::new(editor).arg(&temp_path).status()?;

        if !status.success() {
            return Err(io::Error::new(ErrorKind::Other, "Editor returned error"));
        }

        // Read edited content
        let content = fs::read_to_string(&temp_path)?;

        // Get old content before processing
        let old_content = fs::read_to_string(&self.path)?;

        // Process each line
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            let parts: Vec<&str> = line.splitn(3, ' ').collect();
            if parts.len() != 3 {
                continue;
            }

            let type_str = parts[0];
            let description = parts[2];

            // Normalize single-char types
            let type_ = match type_str {
                "a" => "added",
                "c" => "changed",
                "d" => "deprecated",
                "r" => "removed",
                "f" => "fixed",
                "s" => "security",
                _ => type_str,
            };

            // Add the entry without showing individual diffs
            self.add(
                description,
                &match type_ {
                    "added" | "a" => ChangeType::Added,
                    "changed" | "c" => ChangeType::Changed,
                    "deprecated" | "d" => ChangeType::Deprecated,
                    "removed" | "r" => ChangeType::Removed,
                    "fixed" | "f" => ChangeType::Fixed,
                    "security" | "s" => ChangeType::Security,
                    _ => ChangeType::Changed,
                },
                version,
                None, // No commit credit in review mode
                &[],
                false,
            )?;
        }

        // Show the overall diff
        let new_content = fs::read_to_string(&self.path)?;
        self.show_diff(version, &old_content, &new_content)?;

        Ok(())
    }
}

fn invalid_data(message: String) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

/// The line terminator of `line` (`"\r\n"`, `"\n"`, or `""` for an unterminated last line).
fn line_ending(line: &str) -> &'static str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

/// The newline style to use for text added to `content`.
fn newline_style(content: &str) -> &'static str {
    if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Lines of `content` with their terminators, paired with their byte offsets.
fn lines_with_offsets(content: &str) -> impl Iterator<Item = (usize, &str)> {
    content.split_inclusive('\n').scan(0, |offset, line| {
        let start = *offset;
        *offset += line.len();
        Some((start, line))
    })
}

/// Tracks fenced code blocks and HTML comments, so that examples inside them are not mistaken for
/// changelog headings or link definitions.
#[derive(Default)]
struct MarkdownScanner {
    /// Fence character and length of the currently open code fence.
    open_fence: Option<(char, usize)>,
    in_comment: bool,
}

impl MarkdownScanner {
    /// Feeds the next line, returning whether it is markup that can hold a heading or link
    /// definition: outside code fences and HTML comments, and indented by at most three spaces
    /// (fence delimiter lines count as code).
    fn is_markdown(&mut self, line: &str) -> bool {
        let text = line.trim_end_matches(['\n', '\r']);
        let unindented = text.trim_start_matches(' ');
        let fence = if text.len() - unindented.len() > 3 {
            None
        } else {
            code_fence(unindented)
        };
        if let Some((open_char, open_len)) = self.open_fence {
            if let Some((fence_char, fence_len)) = fence {
                if fence_char == open_char
                    && fence_len >= open_len
                    && unindented[fence_len..].trim().is_empty()
                {
                    self.open_fence = None;
                }
            }
            return false;
        }
        let starts_in_comment = self.in_comment;
        if !starts_in_comment {
            if let Some(fence) = fence {
                self.open_fence = Some(fence);
                return false;
            }
            if text.len() - unindented.len() > 3 {
                // Indented code (or deeply nested text): never a heading or definition, and
                // comment markers in it are literal.
                return false;
            }
        }
        let text = without_code_spans(text);
        self.in_comment = match (text.rfind("<!--"), text.rfind("-->")) {
            (Some(open), Some(close)) => open > close,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => self.in_comment,
        };
        !starts_in_comment
    }
}

/// `line` with inline code spans removed, so that markers quoted in code (such as `` `<!--` ``)
/// are not taken for markup.
fn without_code_spans(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('`') {
        let ticks = rest[open..].len() - rest[open..].trim_start_matches('`').len();
        let after_open = &rest[open + ticks..];
        let delimiter = &rest[open..open + ticks];
        match after_open.find(delimiter) {
            Some(close) => {
                output.push_str(&rest[..open]);
                rest = &after_open[close + ticks..];
            }
            None => break,
        }
    }
    output.push_str(rest);
    output
}

/// The fence character and length when `line` (already unindented) opens or closes a code fence.
fn code_fence(line: &str) -> Option<(char, usize)> {
    let fence_char = line.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let fence_len = line.chars().take_while(|c| *c == fence_char).count();
    // A backtick fence's info string cannot contain backticks; such a line is an inline code span.
    let is_code_span = fence_char == '`' && line[fence_len..].contains('`');
    (fence_len >= 3 && !is_code_span).then_some((fence_char, fence_len))
}

/// A link reference definition starting on one line, such as `[1.0.0]: https://...`.
struct LinkDefinition<'a> {
    label: &'a str,
    /// Byte range of the destination within the line; empty when the destination is not on the
    /// same line as the label.
    destination: Range<usize>,
    /// Whether the whole definition (destination and any title) is on this line.
    single_line: bool,
}

fn parse_link_definition(line: &str) -> Option<LinkDefinition<'_>> {
    let text = line.trim_end_matches(['\n', '\r']);
    let indent = text.len() - text.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = text[indent..].strip_prefix('[')?;
    let label_len = rest.find(']')?;
    let label = &rest[..label_len];
    if label.trim().is_empty() || label.contains('[') {
        return None;
    }
    let after_colon = rest[label_len + 1..].strip_prefix(':')?;
    let destination_text = after_colon.trim_start_matches([' ', '\t']);
    let destination_len = if destination_text.starts_with('<') {
        destination_text.find('>')? + 1
    } else {
        destination_text
            .find([' ', '\t'])
            .unwrap_or(destination_text.len())
    };
    // Anything after the destination must be a link title, otherwise this is prose.
    let after_destination = destination_text[destination_len..].trim();
    let title_closed = match after_destination.chars().next() {
        None => true,
        Some(open @ ('"' | '\'' | '(')) => {
            let close = if open == '(' { ')' } else { open };
            after_destination.len() >= 2 && after_destination.ends_with(close)
        }
        Some(_) => return None,
    };
    let start = text.len() - destination_text.len();
    Some(LinkDefinition {
        label: label.trim(),
        destination: start..start + destination_len,
        single_line: destination_len > 0 && title_closed,
    })
}

/// A replacement of `range` in a source string.
struct Edit {
    range: Range<usize>,
    replacement: String,
}

impl Edit {
    fn insert(at: usize, text: String) -> Self {
        Edit {
            range: at..at,
            replacement: text,
        }
    }
}

fn apply_edits(content: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|edit| edit.range.start);
    for pair in edits.windows(2) {
        assert!(
            pair[0].range.end <= pair[1].range.start && pair[0].range != pair[1].range,
            "release edits must not overlap"
        );
    }
    let mut output = content.to_string();
    for edit in edits.into_iter().rev() {
        output.replace_range(edit.range, &edit.replacement);
    }
    output
}

/// Cuts a release by inserting a heading for `version` under the Unreleased heading and, when the
/// changelog has an `[Unreleased]` link definition, pointing it at the new tag and adding a compare
/// link for `version`. Every other byte of `content` is kept.
fn release_content(content: &str, version: &str, date: &str) -> io::Result<String> {
    if date.contains(['\n', '\r']) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "Release date must be a single line",
        ));
    }
    let changelog = Parser::new()
        .parse(content)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
    if changelog.contains_key(version) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("Version {} already exists in the changelog", version),
        ));
    }
    let unreleased = changelog
        .get("Unreleased")
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "No unreleased section found"))?;
    let released_versions: Vec<&str> = changelog
        .keys()
        .copied()
        .filter(|key| *key != "Unreleased")
        .collect();

    let mut edits = vec![release_heading_edit(
        content,
        unreleased.title,
        version,
        date,
    )?];
    edits.extend(release_link_edits(content, &released_versions, version)?);
    let released = apply_edits(content, edits);

    let parsed = Parser::new()
        .parse(&released)
        .expect("a released changelog must still parse");
    assert!(
        parsed
            .get("Unreleased")
            .is_some_and(|release| release.notes.is_empty()),
        "the Unreleased section must be empty after a release"
    );
    assert!(
        parsed.contains_key(version),
        "the released version must be in the changelog"
    );
    Ok(released)
}

/// Inserts the heading for `version` directly below the Unreleased heading, whose title the parser
/// borrowed from `content`, so the Unreleased notes become the new version's notes.
fn release_heading_edit(
    content: &str,
    unreleased_title: &str,
    version: &str,
    date: &str,
) -> io::Result<Edit> {
    let title_start = unreleased_title
        .as_ptr()
        .addr()
        .checked_sub(content.as_ptr().addr())
        .filter(|start| start + unreleased_title.len() <= content.len())
        .expect("the parsed Unreleased title must point into the changelog");
    let title_end = title_start + unreleased_title.len();
    let line_start = content[..title_start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = content[title_end..]
        .find('\n')
        .map_or(content.len(), |i| title_end + i + 1);
    let heading_line = &content[line_start..line_end];
    if !heading_line.trim_start_matches(' ').starts_with('#') {
        return Err(invalid_data(format!(
            "Unsupported Unreleased heading {:?}: use an ATX heading such as `## [Unreleased]`",
            heading_line.trim_end()
        )));
    }
    // parse-changelog only knows backtick fences, so an example in a `~~~` fence can look like
    // the Unreleased heading.
    let mut scanner = MarkdownScanner::default();
    let heading_is_markdown = lines_with_offsets(content)
        .map(|(offset, line)| (offset, scanner.is_markdown(line)))
        .find(|(offset, _)| *offset == line_start)
        .is_some_and(|(_, is_markdown)| is_markdown);
    if !heading_is_markdown {
        return Err(invalid_data(format!(
            "The Unreleased heading {:?} is inside a code block or comment",
            heading_line.trim_end()
        )));
    }
    let terminator = line_ending(heading_line);
    let nl = if terminator.is_empty() {
        newline_style(content)
    } else {
        terminator
    };

    let new_title = if unreleased_title.starts_with('[') {
        format!("[{}] - {}", version, date)
    } else {
        format!("{} - {}", version, date)
    };
    let new_heading = format!(
        "{}{}{}",
        &content[line_start..title_start],
        new_title,
        &content[title_end..line_end - terminator.len()]
    );

    let after = &content[line_end..];
    let next_line = after.split_inclusive('\n').next();
    let edit = match next_line {
        None if terminator.is_empty() => Edit::insert(line_end, format!("{nl}{nl}{new_heading}")),
        None => Edit::insert(line_end, format!("{nl}{new_heading}{nl}")),
        Some(next) if next.trim().is_empty() && !line_ending(next).is_empty() => {
            let insert_at = line_end + next.len();
            if insert_at == content.len() {
                Edit::insert(insert_at, format!("{new_heading}{nl}"))
            } else {
                Edit::insert(insert_at, format!("{new_heading}{nl}{nl}"))
            }
        }
        Some(_) => Edit::insert(line_end, format!("{nl}{new_heading}{nl}{nl}")),
    };
    Ok(edit)
}

/// Points the `[Unreleased]` link definition at the new tag and adds a definition for `version`
/// right after it. Does nothing when there is no `[Unreleased]` definition.
fn release_link_edits(
    content: &str,
    released_versions: &[&str],
    version: &str,
) -> io::Result<Vec<Edit>> {
    let lines: Vec<(usize, &str)> = lines_with_offsets(content).collect();
    let mut scanner = MarkdownScanner::default();
    let mut unreleased_definitions = Vec::new();
    for (index, &(_, line)) in lines.iter().enumerate() {
        if !scanner.is_markdown(line) {
            continue;
        }
        let Some(definition) = parse_link_definition(line) else {
            continue;
        };
        if definition.label.eq_ignore_ascii_case(version) {
            return Err(invalid_data(format!(
                "A link definition for [{}] already exists",
                definition.label
            )));
        }
        if definition.label.eq_ignore_ascii_case("Unreleased") {
            unreleased_definitions.push((index, definition));
        }
    }
    let (index, definition) = match unreleased_definitions.len() {
        0 => return Ok(Vec::new()),
        1 => unreleased_definitions.remove(0),
        _ => {
            return Err(invalid_data(
                "The changelog has more than one [Unreleased] link definition".to_string(),
            ))
        }
    };

    let (offset, line) = lines[index];
    if !definition.single_line {
        return Err(invalid_data(format!(
            "Cannot update {:?}: write the link definition on a single line",
            line.trim_end()
        )));
    }
    if let Some((_, next)) = lines.get(index + 1) {
        if next.trim_start().starts_with(['"', '\'', '(']) {
            return Err(invalid_data(format!(
                "Cannot update {:?}: put the link title on the same line as the URL",
                line.trim_end()
            )));
        }
    }

    let destination = &line[definition.destination.clone()];
    let angle_bracketed = destination
        .strip_prefix('<')
        .and_then(|d| d.strip_suffix('>'));
    let url = angle_bracketed.unwrap_or(destination);
    let (unreleased_url, version_url) = advance_compare_links(url, released_versions, version)?;
    let delimit = |url: String| {
        if angle_bracketed.is_some() {
            format!("<{}>", url)
        } else {
            url
        }
    };
    let (unreleased_url, version_url) = (delimit(unreleased_url), delimit(version_url));
    let indent = &line[..line.len() - line.trim_start_matches(' ').len()];
    let new_definition = format!("{}[{}]: {}", indent, version, version_url);
    let terminator = line_ending(line);
    let line_end = offset + line.len();
    let insertion = if terminator.is_empty() {
        format!("{}{}", newline_style(content), new_definition)
    } else {
        format!("{}{}", new_definition, terminator)
    };
    Ok(vec![
        Edit {
            range: offset + definition.destination.start..offset + definition.destination.end,
            replacement: unreleased_url,
        },
        Edit::insert(line_end, insertion),
    ])
}

/// Given the `[Unreleased]` URL, returns the new `[Unreleased]` URL and the URL for `version`.
///
/// The URL must compare from the tag of a version in the changelog. That is usually the latest
/// one, but not always: projects that publish prereleases often keep comparing from the last
/// stable tag, so the new version's link spans every prerelease.
fn advance_compare_links(
    url: &str,
    released_versions: &[&str],
    version: &str,
) -> io::Result<(String, String)> {
    // The formatter links a lone Unreleased section to this placeholder tag in GitHub mode.
    if released_versions.is_empty() {
        if let Some(base) = url.strip_suffix("/releases/tag/vUnreleased") {
            return Ok((
                format!("{}/compare/v{}...HEAD", base, version),
                format!("{}/releases/tag/v{}", base, version),
            ));
        }
    }
    let unsupported = || {
        invalid_data(format!(
            "Cannot update the [Unreleased] link {}: expected a URL ending in /compare/<previous tag>...HEAD",
            url
        ))
    };
    let stem = url.strip_suffix("...HEAD").ok_or_else(unsupported)?;
    let compare_at = stem.rfind("/compare/").ok_or_else(unsupported)?;
    let base = &stem[..compare_at + "/compare/".len()];
    let previous_tag = &stem[base.len()..];
    if previous_tag.is_empty() || previous_tag.contains("..") {
        return Err(unsupported());
    }
    // The longest matching version wins: tag v2.0.0-1.0.0 is version 2.0.0-1.0.0, not 1.0.0.
    let released_tag_prefix = released_versions
        .iter()
        .filter_map(|released| {
            previous_tag
                .strip_suffix(released)
                .filter(|prefix| !prefix.ends_with(|c: char| c.is_ascii_digit() || c == '.'))
        })
        .min_by_key(|prefix| prefix.len());
    let tag_prefix = match released_tag_prefix {
        Some(prefix) => prefix,
        None if !released_versions.is_empty() => {
            return Err(invalid_data(format!(
                "Cannot update the [Unreleased] link {}: it compares from {}, which is not the tag of a version in the changelog",
                url, previous_tag
            )))
        }
        None if semver::Version::parse(previous_tag).is_ok() => "",
        None if previous_tag
            .strip_prefix('v')
            .is_some_and(|v| semver::Version::parse(v).is_ok()) =>
        {
            "v"
        }
        None => {
            return Err(invalid_data(format!(
                "Cannot update the [Unreleased] link {}: {} is not a version tag",
                url, previous_tag
            )))
        }
    };
    let new_tag = format!("{}{}", tag_prefix, version);
    Ok((
        format!("{}{}...HEAD", base, new_tag),
        format!("{}{}...{}", base, previous_tag, new_tag),
    ))
}

/// Whether formatting brackets version headings and regenerates GitHub compare links.
fn github_links_enabled() -> bool {
    #[cfg(test)]
    {
        TEST_GITHUB_REPO.with(|cell| cell.borrow().is_some())
    }
    #[cfg(not(test))]
    {
        infer_github_repo().is_some()
    }
}

/// The reference label a release heading links to: its title's version part without brackets,
/// e.g. `v1.0.0` for `## [v1.0.0] - 2024-04-04`.
fn title_link_label(title: &str) -> &str {
    match title
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        Some((label, _)) => label,
        None => title
            .split_once(" - ")
            .map_or(title, |(version, _)| version),
    }
}

/// Whether `label` names a link the formatter regenerates in GitHub mode: one per release.
fn is_managed_link_label(label: &str, changelog: &IndexMap<&str, Release>) -> bool {
    changelog
        .values()
        .any(|release| title_link_label(release.title).eq_ignore_ascii_case(label))
}

fn remove_managed_link_definitions(notes: &str, changelog: &IndexMap<&str, Release>) -> String {
    let mut scanner = MarkdownScanner::default();
    notes
        .lines()
        .filter(|line| {
            !(scanner.is_markdown(line)
                && parse_link_definition(line).is_some_and(|definition| {
                    definition.single_line && is_managed_link_label(definition.label, changelog)
                }))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Wraps the version in a release title in brackets, keeping everything after it.
fn bracketed_title(title: &str) -> String {
    let (version, rest) = match title.split_once(" - ") {
        Some((version, rest)) => (version, Some(rest)),
        None => (title, None),
    };
    let version = if version.starts_with('[') {
        version.to_string()
    } else {
        format!("[{}]", version)
    };
    match rest {
        Some(rest) => format!("{} - {}", version, rest),
        None => version,
    }
}

/// Whether a release version is a SemVer prerelease, such as `4.0.0-alpha.3`.
fn is_prerelease(version: &str) -> bool {
    semver::Version::parse(version.trim_start_matches('v'))
        .is_ok_and(|version| !version.pre.is_empty())
}

/// The destinations of the single-line link definitions in `original`, by lowercased label.
fn existing_link_destinations(original: &str) -> HashMap<String, String> {
    let mut scanner = MarkdownScanner::default();
    original
        .lines()
        .filter(|line| scanner.is_markdown(line))
        .filter_map(|line| {
            let definition = parse_link_definition(line)?;
            let destination = line.get(definition.destination.clone())?;
            (definition.single_line && !destination.starts_with('<'))
                .then(|| (definition.label.to_lowercase(), destination.to_string()))
        })
        .collect()
}

fn changelog_to_markdown(
    changelog: &IndexMap<&str, Release>,
    original: &str,
    _git_range_url: Option<&str>,
) -> String {
    let add_links = github_links_enabled();
    let header = extract_header(original, changelog.values().next().map(|r| r.title));
    let header = if add_links {
        remove_managed_link_definitions(header, changelog)
    } else {
        header.to_string()
    };
    let mut output = header.trim_end().to_string();
    let mut version_links = Vec::new();

    for (version, release) in changelog {
        let notes = if add_links {
            remove_managed_link_definitions(release.notes, changelog)
        } else {
            release.notes.to_string()
        };
        if !output.is_empty() {
            output.truncate(output.trim_end().len());
            output.push_str("\n\n");
        }
        let title = if add_links {
            bracketed_title(release.title)
        } else {
            release.title.to_string()
        };
        output.push_str(&format!("## {}\n\n", title));

        // Keep text before the first category, and every category that has content.
        let mut kept_lines: Vec<&str> = Vec::new();
        let mut section_header: Option<&str> = None;
        let mut section_lines: Vec<&str> = Vec::new();
        let mut scanner = MarkdownScanner::default();
        for line in notes.lines() {
            if scanner.is_markdown(line) && line.trim_start_matches(' ').starts_with("### ") {
                keep_section(section_header, &mut section_lines, &mut kept_lines);
                section_header = Some(line);
            } else {
                section_lines.push(line);
            }
        }
        keep_section(section_header, &mut section_lines, &mut kept_lines);
        if !kept_lines.is_empty() {
            output.push_str(&kept_lines.join("\n"));
            output.push('\n');
        }

        version_links.push((title_link_label(release.title).to_string(), *version));
    }

    if add_links && !version_links.is_empty() {
        let existing = existing_link_destinations(original);
        output.truncate(output.trim_end().len());
        output.push_str("\n\n");
        for (i, (label, version)) in version_links.iter().enumerate() {
            let url = if let Some((owner, repo)) = infer_github_repo() {
                let base = format!("https://github.com/{}/{}", owner, repo);
                let older = &version_links[i + 1..];
                // A prerelease compares with the release before it. Unreleased and stable
                // releases compare with the previous stable release, as their notes cover
                // everything since it.
                let previous = if is_prerelease(version) {
                    older.first()
                } else {
                    older
                        .iter()
                        .find(|(_, older_version)| !is_prerelease(older_version))
                        .or(older.first())
                };
                match previous {
                    // For first release, link to the release tag
                    None => format!("{}/releases/tag/v{}", base, version),
                    Some((_, previous)) if *version == "Unreleased" => {
                        format!("{}/compare/v{}...HEAD", base, previous)
                    }
                    Some((_, previous)) => {
                        // Keep a compare link someone chose for this release, such as one
                        // from a prerelease the changelog has no heading for.
                        let compare = format!("{}/compare/", base);
                        let target = format!("...v{}", version);
                        match existing.get(&label.to_lowercase()) {
                            Some(url) if url.starts_with(&compare) && url.ends_with(&target) => {
                                url.clone()
                            }
                            _ => format!("{}v{}{}", compare, previous, target),
                        }
                    }
                }
            } else {
                continue;
            };
            output.push_str(&format!("[{}]: {}\n", label, url));
        }
    }
    output.truncate(output.trim_end().len());
    output.push('\n');
    output
}

/// Moves a section's lines into `kept`: always for text before the first category heading
/// (`header` is `None`), and for a category only when it has content.
fn keep_section<'a>(header: Option<&'a str>, lines: &mut Vec<&'a str>, kept: &mut Vec<&'a str>) {
    match header {
        None => kept.append(lines),
        Some(header) if lines.iter().any(|line| !line.trim().is_empty()) => {
            kept.push(header);
            kept.append(lines);
        }
        Some(_) => lines.clear(),
    }
}

/// Everything before the first release heading.
fn extract_header<'a>(original: &'a str, first_release_title: Option<&str>) -> &'a str {
    let mut scanner = MarkdownScanner::default();
    let first_release_heading = lines_with_offsets(original).find(|(_, line)| {
        scanner.is_markdown(line)
            && line
                .trim_start_matches(' ')
                .strip_prefix("## ")
                .is_some_and(|title| Some(title.trim()) == first_release_title)
    });
    match (first_release_heading, original.find("\n## ")) {
        (Some((offset, _)), _) => &original[..offset],
        (None, Some(idx)) => &original[..idx],
        (None, None) => original,
    }
}

/// Fails when formatting `original` into `rendered` would drop a line of content. Blank lines,
/// release and category headings (which formatting rewrites, or drops when empty) and, when links
/// are regenerated, the per-release link definitions are exempt.
fn ensure_no_content_lost(
    changelog: &IndexMap<&str, Release>,
    original: &str,
    rendered: &str,
    links_regenerated: bool,
) -> io::Result<()> {
    let mut available: HashMap<&str, usize> = HashMap::new();
    for line in rendered.lines() {
        *available.entry(line.trim_end()).or_default() += 1;
    }
    let release_titles: HashSet<&str> = changelog.values().map(|release| release.title).collect();
    let mut scanner = MarkdownScanner::default();
    let lines: Vec<&str> = original.lines().collect();
    for (index, line) in lines.iter().copied().enumerate() {
        let text = line.trim_end();
        let unindented = text.trim_start_matches(' ');
        // Lines indented by four or more spaces are code, never headings or definitions.
        let is_block = scanner.is_markdown(line) && text.len() - unindented.len() <= 3;
        let managed_definition = if is_block && links_regenerated {
            parse_link_definition(line)
                .filter(|definition| is_managed_link_label(definition.label, changelog))
        } else {
            None
        };
        if managed_definition
            .as_ref()
            .is_some_and(|definition| !definition.single_line)
        {
            return Err(invalid_data(format!(
                "Cannot regenerate the link definition {:?}: write it on a single line",
                text
            )));
        }
        if managed_definition.is_some()
            && lines
                .get(index + 1)
                .is_some_and(|next| next.trim_start().starts_with(['"', '\'', '(']))
        {
            return Err(invalid_data(format!(
                "Cannot regenerate the link definition {:?}: put its title on the same line as the URL",
                text
            )));
        }
        let exempt = unindented.is_empty()
            || (is_block && unindented.starts_with("### "))
            || (is_block
                && unindented
                    .strip_prefix("## ")
                    .is_some_and(|title| release_titles.contains(title.trim())))
            || managed_definition.is_some();
        if exempt {
            continue;
        }
        match available.get_mut(text) {
            Some(count) if *count > 0 => *count -= 1,
            _ => {
                return Err(invalid_data(format!(
                    "Refusing to write CHANGELOG.md: formatting would drop the line {:?}",
                    text
                )))
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parse_changelog::Parser;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_normalize_github_username() {
        assert_eq!(normalize_github_username("schpet"), "schpet");
        assert_eq!(normalize_github_username("@SchPet"), "schpet");
        assert_eq!(normalize_github_username("  @schpetbot  "), "schpetbot");
    }

    #[test]
    fn test_normalize_excluded_users_dedupes_and_ignores_empty() {
        let users = vec![
            "schpet".to_string(),
            "@SchPet".to_string(),
            "  ".to_string(),
            "@schpetbot".to_string(),
        ];
        let normalized = normalize_excluded_users(&users);
        assert_eq!(normalized.len(), 2);
        assert!(normalized.contains("schpet"));
        assert!(normalized.contains("schpetbot"));
    }

    #[test]
    fn test_format_description_with_pr_credit_included_author() {
        let excluded_users = HashSet::new();
        let credit = PrCredit {
            number: 42,
            url: "https://github.com/owner/repo/pull/42".to_string(),
            author: "contributor".to_string(),
        };
        let result = format_description_with_pr_credit("fix bug", &credit, &excluded_users);
        assert_eq!(
            result,
            "fix bug ([#42](https://github.com/owner/repo/pull/42); thanks @contributor)"
        );
    }

    #[test]
    fn test_format_description_with_pr_credit_excluded_author() {
        let excluded_users = normalize_excluded_users(&["@SchPet".to_string()]);
        let credit = PrCredit {
            number: 42,
            url: "https://github.com/owner/repo/pull/42".to_string(),
            author: "schpet".to_string(),
        };
        let result = format_description_with_pr_credit("fix bug", &credit, &excluded_users);
        assert_eq!(result, "fix bug");
    }

    #[test]
    fn test_changelog_with_github_urls() {
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));

        let input = r#"# Changelog

## Unreleased

### Added
- New feature

## 1.0.0 - 2025-01-01

### Added
- Initial release"#;

        let expected = r#"# Changelog

## [Unreleased]

### Added
- New feature

## [1.0.0] - 2025-01-01

### Added
- Initial release

[Unreleased]: https://github.com/owner/repo/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0
"#;

        let parser = Parser::new();
        let changelog = parser.parse(input).unwrap();
        let markdown = changelog_to_markdown(&changelog, input, None);

        assert_eq!(markdown, expected);
    }

    #[test]
    fn test_init_creates_changelog() {
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path().join("CHANGELOG.md");

        let changelog = Changelog {
            path: temp_path.into(),
        };

        // First initialization should succeed
        changelog.init().unwrap();
        assert!(changelog.path.exists());

        // Content should match expected template
        let content = fs::read_to_string(&changelog.path).unwrap();
        assert!(content.contains("# Changelog"));
        assert!(content.contains("## Unreleased"));

        // Parse the content to verify structure
        let parser = Parser::new();
        let parsed = parser.parse(&content).unwrap();
        assert!(parsed.contains_key("Unreleased"));

        // Second initialization should not error but should warn
        changelog.init().unwrap();
    }

    #[test]
    fn test_changelog_to_markdown() {
        set_test_github_repo(None, None);
        let content = r#"# Changelog
All notable changes to this project will be documented in this file.

## [Unreleased]

## [1.0.0] - 2025-01-01

### Added

- First release
- Cool new feature
"#;
        let parser = Parser::new();
        let changelog = parser.parse(content).unwrap();

        let markdown = changelog_to_markdown(&changelog, content, None);

        let expected = r#"# Changelog
All notable changes to this project will be documented in this file.

## [Unreleased]

## [1.0.0] - 2025-01-01

### Added

- First release
- Cool new feature
"#;
        assert_eq!(markdown, expected);
    }

    #[test]
    fn test_fmt_is_idempotent() {
        set_test_github_repo(None, None);
        let initial_content = r#"# Changelog

## [Unreleased]

### Added
- Feature A

## [1.0.0] - 2025-01-01

### Added
- Initial release"#;

        let parser = Parser::new();

        // First format without GitHub links
        let first_parse = parser.parse(initial_content).unwrap();
        let first_format = changelog_to_markdown(&first_parse, initial_content, None);

        // Second format without GitHub links
        let second_parse = parser.parse(&first_format).unwrap();
        let second_format = changelog_to_markdown(&second_parse, &first_format, None);

        // Formats should be identical without GitHub links (ignoring trailing whitespace)
        assert_eq!(first_format.trim_end(), second_format.trim_end());

        // Now test with GitHub links
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));

        // First format with GitHub links
        let github_parse = parser.parse(initial_content).unwrap();
        let github_format = changelog_to_markdown(&github_parse, initial_content, None);

        // Second format with GitHub links
        let github_second_parse = parser.parse(&github_format).unwrap();
        let github_second_format =
            changelog_to_markdown(&github_second_parse, &github_format, None);

        // Formats should be identical with GitHub links (ignoring trailing whitespace)
        assert_eq!(github_format.trim_end(), github_second_format.trim_end());

        // Verify GitHub links are present
        assert!(github_format.contains("//github.com/owner/repo"));
        assert!(github_format
            .contains("[Unreleased]: https://github.com/owner/repo/compare/v1.0.0...HEAD"));
        assert!(
            github_format.contains("[1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0")
        );
    }

    #[test]
    fn test_changelog_format_exact() {
        set_test_github_repo(None, None);
        let input = r#"# Changelog

## [Unreleased]

### Added

- stuff

### Changed

### Deprecated

### Removed

### Fixed

### Security

## [1.0.0]

### Added

- things"#;

        let expected = r#"# Changelog

## [Unreleased]

### Added

- stuff

## [1.0.0]

### Added

- things
"#;

        let parser = Parser::new();
        let changelog = parser.parse(input).unwrap();
        let markdown = changelog_to_markdown(&changelog, input, None);

        assert_eq!(markdown, expected);
    }

    #[test]
    fn test_changelog_format_with_date() {
        set_test_github_repo(None, None);
        let input = r#"# Changelog

## [1.0.0] - 2025-02-06

### Added
- Initial release"#;

        let expected = r#"# Changelog

## [1.0.0] - 2025-02-06

### Added
- Initial release
"#;

        let parser = Parser::new();
        let changelog = parser.parse(input).unwrap();
        let markdown = changelog_to_markdown(&changelog, input, None);

        assert_eq!(markdown, expected);
    }

    #[test]
    fn test_add_entry_to_section() {
        set_test_github_repo(None, None);
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path().join("CHANGELOG.md");

        // Create initial changelog
        fs::write(
            &temp_path,
            r#"# Changelog

## [Unreleased]

### Added

- one
- two

### Changed

- changed

## [1.0.0] - 2000-01-01

### Added

- something
"#,
        )
        .unwrap();

        let changelog = Changelog {
            path: temp_path.into(),
        };

        // Add new entry
        changelog
            .add("three", &ChangeType::Added, None, None, &[], false)
            .unwrap();

        // Verify result
        let content = fs::read_to_string(&changelog.path).unwrap();
        let expected = r#"# Changelog

## [Unreleased]

### Added

- one
- two
- three

### Changed

- changed

## [1.0.0] - 2000-01-01

### Added

- something
"#;
        assert_eq!(content, expected);
    }

    #[test]
    fn test_preserve_original_header_custom() {
        let input = r#"Custom Header Line 1
Custom Header Line 2

## [Unreleased]

### Added

- entry
"#;
        let parser = Parser::new();
        let changelog = parser.parse(input).unwrap();
        let markdown = changelog_to_markdown(&changelog, input, None);
        assert!(markdown.contains("Custom Header Line 1"));
        assert!(markdown.contains("Custom Header Line 2"));
    }

    #[test]
    fn test_add_entry_creates_missing_section() {
        set_test_github_repo(None, None);
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path().join("CHANGELOG.md");

        // Create initial changelog without Added section
        fs::write(
            &temp_path,
            r#"# Changelog

## [Unreleased]

### Changed

- something changed

## [1.0.0] - 2000-01-01

### Added

- something
"#,
        )
        .unwrap();

        let changelog = Changelog {
            path: temp_path.into(),
        };

        // Add new entry that requires Added section
        changelog
            .add("new feature", &ChangeType::Added, None, None, &[], false)
            .unwrap();

        // Verify result
        let content = fs::read_to_string(&changelog.path).unwrap();
        let expected = r#"# Changelog

## [Unreleased]

### Added

- new feature

### Changed

- something changed

## [1.0.0] - 2000-01-01

### Added

- something
"#;
        assert_eq!(content, expected);
    }

    #[test]
    fn test_search_replace_block_format() {
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        let input = r#"# Changelog

## [Unreleased]

### Added
- New feature

## [1.0.0] - 2025-01-01

### Added
- Initial release

[Unreleased]: //incorrect/link
[1.0.0]: //incorrect/link
[0.9.0]: //incorrect/link
"#;
        let parser = parse_changelog::Parser::new();
        let changelog = parser.parse(input).unwrap();
        let markdown = changelog_to_markdown(&changelog, input, None);

        // Managed link definitions are regenerated; the orphan [0.9.0] definition is kept as-is.
        assert!(!markdown.contains("[Unreleased]: //incorrect/link"));
        assert!(!markdown.contains("[1.0.0]: //incorrect/link"));
        assert!(
            markdown.contains("[Unreleased]: https://github.com/owner/repo/compare/v1.0.0...HEAD")
        );
        assert!(markdown.contains("[1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0"));
        assert!(markdown.contains("[0.9.0]: //incorrect/link"));
    }

    #[test]
    fn test_update_incorrect_links() {
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        let input = r#"# Changelog

## [Unreleased]

### Added
- New feature

## [1.0.0] - 2025-01-01

### Added
- Initial release

[Unreleased]: //incorrect/link
[1.0.0]: //incorrect/link
"#;
        let parser = parse_changelog::Parser::new();
        let changelog = parser.parse(input).unwrap();
        let markdown = changelog_to_markdown(&changelog, input, None);
        let expected = r#"# Changelog

## [Unreleased]

### Added
- New feature

## [1.0.0] - 2025-01-01

### Added
- Initial release

[Unreleased]: https://github.com/owner/repo/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0
"#;
        assert_eq!(markdown, expected);
    }

    #[test]
    fn test_multiline_changelog_entries() {
        set_test_github_repo(None, None);
        let temp_dir = TempDir::new().unwrap();
        let temp_path = temp_dir.path().join("CHANGELOG.md");

        // Create initial changelog with multiline entries
        fs::write(
            &temp_path,
            r#"# Changelog

## Unreleased

### Added

- some change
- this entry
  has multiple lines
- this one does not

"#,
        )
        .unwrap();

        let changelog = Changelog {
            path: temp_path.into(),
        };

        // Add new entry - this should not break multiline entries
        changelog
            .add(
                "new single line entry",
                &ChangeType::Added,
                None,
                None,
                &[],
                false,
            )
            .unwrap();

        // Verify result - multiline entries should be preserved
        let content = fs::read_to_string(&changelog.path).unwrap();

        // The multiline entry should still exist with proper indentation
        assert!(content.contains("- this entry\n  has multiple lines"));
        assert!(content.contains("- new single line entry"));

        // Verify the structure is still intact
        let parser = Parser::new();
        let parsed = parser.parse(&content).unwrap();
        assert!(parsed.contains_key("Unreleased"));
    }

    const BRACKETED_WITH_LINKS: &str = "# Changelog

## [Unreleased]

Intro prose.

### Added

- thing

## [1.0.0] - 2026-01-01

### Fixed

- bug

[Unreleased]: https://example.com/compare/v1.0.0...HEAD
[1.0.0]: https://example.com/compare/v0.9.0...v1.0.0
";

    const BARE_WITHOUT_LINKS: &str = "# Changelog

## Unreleased

Intro prose.

### Added

- thing

## 1.0.0 - 2026-01-01

### Fixed

- bug
";

    fn changelog_in_temp_dir(content: &str) -> (TempDir, Changelog) {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("CHANGELOG.md");
        fs::write(&path, content).unwrap();
        (temp_dir, Changelog { path: path.into() })
    }

    fn released(content: &str, version_or_type: &str) -> String {
        let (_dir, changelog) = changelog_in_temp_dir(content);
        changelog
            .release(version_or_type, Some("2026-11-30"))
            .unwrap();
        fs::read_to_string(&changelog.path).unwrap()
    }

    fn formatted(content: &str) -> String {
        let (_dir, changelog) = changelog_in_temp_dir(content);
        changelog.fmt().unwrap();
        fs::read_to_string(&changelog.path).unwrap()
    }

    #[test]
    fn test_release_bracketed_keeps_content_and_advances_links() {
        let expected = "# Changelog

## [Unreleased]

## [1.1.0] - 2026-11-30

Intro prose.

### Added

- thing

## [1.0.0] - 2026-01-01

### Fixed

- bug

[Unreleased]: https://example.com/compare/v1.1.0...HEAD
[1.1.0]: https://example.com/compare/v1.0.0...v1.1.0
[1.0.0]: https://example.com/compare/v0.9.0...v1.0.0
";
        set_test_github_repo(None, None);
        assert_eq!(released(BRACKETED_WITH_LINKS, "1.1.0"), expected);
        // The repository's origin must not change what release writes.
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        assert_eq!(released(BRACKETED_WITH_LINKS, "1.1.0"), expected);
    }

    #[test]
    fn test_release_bare_keeps_style_without_links() {
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        let expected = "# Changelog

## Unreleased

## 1.1.0 - 2026-11-30

Intro prose.

### Added

- thing

## 1.0.0 - 2026-01-01

### Fixed

- bug
";
        assert_eq!(released(BARE_WITHOUT_LINKS, "minor"), expected);
    }

    #[test]
    fn test_release_preserves_line_endings_tag_prefix_and_other_lines() {
        let input = [
            "# Changelog",
            "",
            "See [keep a changelog][kac].",
            "",
            "## [Unreleased]",
            "### Fixed",
            "- fix",
            "",
            "## [2.0.0-rc.1]",
            "",
            "- first",
            "",
            "[link text](https://example.com) leads this paragraph.",
            "",
            "[kac]: https://keepachangelog.com",
            "[unreleased]: https://git.example.com/o/r/-/compare/release/v2.0.0-rc.1...HEAD \"Unreleased changes\"",
            "[2.0.0-rc.1]: https://git.example.com/o/r/-/tags/release/v2.0.0-rc.1",
        ]
        .join("\r\n");
        let expected = [
            "# Changelog",
            "",
            "See [keep a changelog][kac].",
            "",
            "## [Unreleased]",
            "",
            "## [2.0.0] - 2026-11-30",
            "",
            "### Fixed",
            "- fix",
            "",
            "## [2.0.0-rc.1]",
            "",
            "- first",
            "",
            "[link text](https://example.com) leads this paragraph.",
            "",
            "[kac]: https://keepachangelog.com",
            "[unreleased]: https://git.example.com/o/r/-/compare/release/v2.0.0...HEAD \"Unreleased changes\"",
            "[2.0.0]: https://git.example.com/o/r/-/compare/release/v2.0.0-rc.1...release/v2.0.0",
            "[2.0.0-rc.1]: https://git.example.com/o/r/-/tags/release/v2.0.0-rc.1",
        ]
        .join("\r\n");
        assert_eq!(released(&input, "2.0.0"), expected);
    }

    #[test]
    fn test_release_ignores_lookalikes_in_code_and_comments() {
        let input = "# Changelog

<!--
[Unreleased]: https://decoy.example.com/compare/v9.9.9...HEAD
-->

## [Unreleased]

### Added

- docs example:

  ```markdown
  ## [Unreleased]

  [Unreleased]: https://decoy.example.com/compare/v0.0.1...HEAD
  ```

## [1.0.0]

- initial

[Unreleased]: https://example.com/compare/v1.0.0...HEAD
";
        let output = released(input, "1.1.0");
        let expected = input
            .replacen(
                "## [Unreleased]\n\n### Added",
                "## [Unreleased]\n\n## [1.1.0] - 2026-11-30\n\n### Added",
                1,
            )
            .replacen(
                "[Unreleased]: https://example.com/compare/v1.0.0...HEAD\n",
                "[Unreleased]: https://example.com/compare/v1.1.0...HEAD\n[1.1.0]: https://example.com/compare/v1.0.0...v1.1.0\n",
                1,
            );
        assert_eq!(output, expected);
    }

    #[test]
    fn test_release_compares_from_last_stable_across_prereleases() {
        let input = "# Changelog

## [Unreleased]

- final

## [2.0.0-alpha.1] - 2026-11-01

- preview

## [1.0.0] - 2026-10-01

- stable

[2.0.0-alpha.1]: https://example.com/compare/v1.0.0...v2.0.0-alpha.1
[Unreleased]: https://example.com/compare/v1.0.0...HEAD
[1.0.0]: https://example.com/releases/tag/v1.0.0
";
        let expected = input
            .replacen(
                "## [Unreleased]\n\n",
                "## [Unreleased]\n\n## [2.0.0] - 2026-11-30\n\n",
                1,
            )
            .replacen(
                "[Unreleased]: https://example.com/compare/v1.0.0...HEAD\n",
                "[Unreleased]: https://example.com/compare/v2.0.0...HEAD\n[2.0.0]: https://example.com/compare/v1.0.0...v2.0.0\n",
                1,
            );
        assert_eq!(released(input, "2.0.0"), expected);
    }

    #[test]
    fn test_release_first_version_from_generated_release_link() {
        let input = "# Changelog

## [Unreleased]

### Added

- everything

[Unreleased]: https://github.com/owner/repo/releases/tag/vUnreleased
";
        let expected = "# Changelog

## [Unreleased]

## [0.1.0] - 2026-11-30

### Added

- everything

[Unreleased]: https://github.com/owner/repo/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/owner/repo/releases/tag/v0.1.0
";
        assert_eq!(released(input, "0.1.0"), expected);
    }

    #[test]
    fn test_release_heading_at_end_of_file() {
        assert_eq!(
            released("# Changelog\n\n## Unreleased", "0.1.0"),
            "# Changelog\n\n## Unreleased\n\n## 0.1.0 - 2026-11-30"
        );
        assert_eq!(
            released("# Changelog\n\n## Unreleased\n", "0.1.0"),
            "# Changelog\n\n## Unreleased\n\n## 0.1.0 - 2026-11-30\n"
        );
    }

    #[test]
    fn test_release_errors_leave_file_untouched() {
        let with_links = |unreleased_link: &str| {
            BRACKETED_WITH_LINKS.replace(
                "[Unreleased]: https://example.com/compare/v1.0.0...HEAD",
                unreleased_link,
            )
        };
        let cases = [
            ("version exists", BRACKETED_WITH_LINKS.to_string(), "1.0.0", "2026-11-30"),
            (
                "link without compare path",
                with_links("[Unreleased]: https://example.com/commits/HEAD"),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "link compares from a stale version",
                with_links("[Unreleased]: https://example.com/compare/v0.9.0...HEAD"),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "link version only shares a suffix",
                with_links("[Unreleased]: https://example.com/compare/v11.0.0...HEAD"),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "duplicate unreleased link",
                with_links(
                    "[Unreleased]: https://example.com/compare/v1.0.0...HEAD\n[unreleased]: https://example.com/compare/v1.0.0...HEAD",
                ),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "destination on the next line",
                with_links("[Unreleased]:\n  https://example.com/compare/v1.0.0...HEAD"),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "link title continues on the next line",
                with_links("[Unreleased]: https://example.com/compare/v1.0.0...HEAD \"Unreleased\nchanges\""),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "new version already has a link",
                with_links("[1.1.0]: https://example.com/elsewhere"),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "unreleased heading only inside a tilde fence",
                "# Changelog\n\n## [1.0.0]\n\n- template:\n\n  ~~~markdown\n  ## [Unreleased]\n  ~~~\n".to_string(),
                "1.1.0",
                "2026-11-30",
            ),
            (
                "multi-line date",
                BRACKETED_WITH_LINKS.to_string(),
                "1.1.0",
                "2026-11-30\n## [9.9.9]",
            ),
        ];
        for (name, input, version, date) in cases {
            let (_dir, changelog) = changelog_in_temp_dir(&input);
            assert!(
                changelog.release(version, Some(date)).is_err(),
                "expected an error for: {name}"
            );
            assert_eq!(
                fs::read_to_string(&changelog.path).unwrap(),
                input,
                "file changed for: {name}"
            );
        }
    }

    #[test]
    fn test_fmt_keeps_bracketed_headings_links_and_prose() {
        set_test_github_repo(None, None);
        assert_eq!(formatted(BRACKETED_WITH_LINKS), BRACKETED_WITH_LINKS);
    }

    #[test]
    fn test_fmt_keeps_bare_headings_and_prose() {
        set_test_github_repo(None, None);
        assert_eq!(formatted(BARE_WITHOUT_LINKS), BARE_WITHOUT_LINKS);
    }

    #[test]
    fn test_fmt_keeps_fenced_lines_and_files_without_a_title() {
        set_test_github_repo(None, None);
        let input = "## [Unreleased]

### Added

- example:

  ```
  ## Example
  ### Added
  ### Changed
  ```

- indented:

      ### Example
      ### Other

## [1.0.0]

Released without categories.
";
        assert_eq!(formatted(input), input);
    }

    #[test]
    fn test_fmt_github_mode_regenerates_version_links_only() {
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        let input = "# Changelog

## Unreleased

Intro prose.

### Added

- thing

## 1.0.0 - 2026-01-01 - LTS

### Fixed

- bug

[kac]: https://keepachangelog.com
[0.9.0]: https://example.com/orphan
[1.0.0]: https://example.com/stale
";
        let expected = "# Changelog

## [Unreleased]

Intro prose.

### Added

- thing

## [1.0.0] - 2026-01-01 - LTS

### Fixed

- bug

[kac]: https://keepachangelog.com
[0.9.0]: https://example.com/orphan

[Unreleased]: https://github.com/owner/repo/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0
";
        let output = formatted(input);
        assert_eq!(output, expected);
        assert_eq!(formatted(&output), expected);
    }

    #[test]
    fn test_fmt_github_mode_links_stable_releases_past_prereleases() {
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        let input = "# Changelog

## [Unreleased]

- next

## [2.0.0] - 2026-02-01

- stable

## [2.0.0-alpha.3] - 2026-01-20

- third alpha

## [2.0.0-alpha.1] - 2026-01-10

- first alpha

## [1.0.0] - 2026-01-01

- initial

[2.0.0-alpha.3]: https://github.com/owner/repo/compare/v2.0.0-alpha.2...v2.0.0-alpha.3
[2.0.0]: https://github.com/owner/repo/compare/v2.0.0-alpha.3...v2.0.0
";
        let expected = "# Changelog

## [Unreleased]

- next

## [2.0.0] - 2026-02-01

- stable

## [2.0.0-alpha.3] - 2026-01-20

- third alpha

## [2.0.0-alpha.1] - 2026-01-10

- first alpha

## [1.0.0] - 2026-01-01

- initial

[Unreleased]: https://github.com/owner/repo/compare/v2.0.0...HEAD
[2.0.0]: https://github.com/owner/repo/compare/v2.0.0-alpha.3...v2.0.0
[2.0.0-alpha.3]: https://github.com/owner/repo/compare/v2.0.0-alpha.2...v2.0.0-alpha.3
[2.0.0-alpha.1]: https://github.com/owner/repo/compare/v1.0.0...v2.0.0-alpha.1
[1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0
";
        let output = formatted(input);
        assert_eq!(output, expected);
        assert_eq!(formatted(&output), expected);

        // Without links to keep, a stable release compares with the previous stable one.
        let without_links = input.split("\n[").next().expect("input has links");
        let regenerated = formatted(&format!("{}\n", without_links));
        assert!(regenerated
            .contains("[2.0.0]: https://github.com/owner/repo/compare/v1.0.0...v2.0.0\n"));
        assert!(regenerated.contains(
            "[2.0.0-alpha.3]: https://github.com/owner/repo/compare/v2.0.0-alpha.1...v2.0.0-alpha.3\n"
        ));
    }

    #[test]
    fn test_fmt_refuses_to_drop_unparsed_sections() {
        set_test_github_repo(None, None);
        let input = "# Changelog

## [Unreleased]

- thing

## Notes

Not a release, so the parser skips this paragraph.

## [1.0.0]

- initial
";
        let (_dir, changelog) = changelog_in_temp_dir(input);
        assert!(changelog.fmt().is_err());
        assert_eq!(fs::read_to_string(&changelog.path).unwrap(), input);
    }

    #[test]
    fn test_add_keeps_prose_and_links() {
        set_test_github_repo(None, None);
        let (_dir, changelog) = changelog_in_temp_dir(BRACKETED_WITH_LINKS);
        changelog
            .add("another", &ChangeType::Added, None, None, &[], false)
            .unwrap();
        assert_eq!(
            fs::read_to_string(&changelog.path).unwrap(),
            BRACKETED_WITH_LINKS.replace("- thing\n", "- thing\n- another\n")
        );
    }

    #[test]
    fn test_release_link_edge_forms() {
        // Comment opener quoted in inline code, angle-bracketed destination.
        let input = "# Changelog

## [Unreleased]

- escape `<!--` in notes

## [1.0.0]

- initial

[Unreleased]: <https://example.com/compare/v1.0.0...HEAD>
";
        let expected = input
            .replacen(
                "## [Unreleased]\n\n",
                "## [Unreleased]\n\n## [1.1.0] - 2026-11-30\n\n",
                1,
            )
            .replacen(
                "[Unreleased]: <https://example.com/compare/v1.0.0...HEAD>\n",
                "[Unreleased]: <https://example.com/compare/v1.1.0...HEAD>\n[1.1.0]: <https://example.com/compare/v1.0.0...v1.1.0>\n",
                1,
            );
        assert_eq!(released(input, "1.1.0"), expected);

        // Labels match after trimming; angle-bracketed destinations may contain spaces.
        let input = "# Changelog

## [Unreleased]

- next

## [1.0.0]

- initial

[ Unreleased ]: <https://example.com/a b/compare/v1.0.0...HEAD>
";
        assert!(released(input, "1.1.0").ends_with(
            "[ Unreleased ]: <https://example.com/a b/compare/v1.1.0...HEAD>\n[1.1.0]: <https://example.com/a b/compare/v1.0.0...v1.1.0>\n"
        ));

        // A line starting with a triple-backtick code span does not open a fence.
        let input = "# Changelog

## [Unreleased]

- next

## [1.0.0]

```inline``` code span

[Unreleased]: https://example.com/compare/v1.0.0...HEAD
";
        assert!(released(input, "1.1.0").ends_with(
            "[Unreleased]: https://example.com/compare/v1.1.0...HEAD\n[1.1.0]: https://example.com/compare/v1.0.0...v1.1.0\n"
        ));

        // The tag is the longest version it ends with.
        let input = "# Changelog

## [Unreleased]

- next

## [2.0.0-1.0.0]

- odd

## [1.0.0]

- initial

[Unreleased]: https://example.com/compare/v2.0.0-1.0.0...HEAD
";
        assert!(released(input, "2.0.1").ends_with(
            "[Unreleased]: https://example.com/compare/v2.0.1...HEAD\n[2.0.1]: https://example.com/compare/v2.0.0-1.0.0...v2.0.1\n"
        ));
    }

    #[test]
    fn test_fmt_github_mode_labels_and_lookalikes() {
        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        let input = "# Changelog

## Unreleased

[Unreleased]: cannot be deployed before QA approval.

## v1.0.0 - 2024-04-04

- initial
";
        let expected = "# Changelog

## [Unreleased]

[Unreleased]: cannot be deployed before QA approval.

## [v1.0.0] - 2024-04-04

- initial

[Unreleased]: https://github.com/owner/repo/compare/v1.0.0...HEAD
[v1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0
";
        assert_eq!(formatted(input), expected);

        // Labels come from the heading up to its closing bracket; other definitions are kept.
        let input = "# Changelog

## [v2.0.0] (2025-01-01)

- see [1.0.0]

[1.0.0]: https://example.com/independent
";
        let expected = "# Changelog

## [v2.0.0] (2025-01-01)

- see [1.0.0]

[1.0.0]: https://example.com/independent

[v2.0.0]: https://github.com/owner/repo/releases/tag/v2.0.0
";
        assert_eq!(formatted(input), expected);
    }

    #[test]
    fn test_fmt_preamble_title_and_definitions() {
        set_test_github_repo(None, None);
        let h2_title = "## Changelog

Introduction.

## [Unreleased]

- thing
";
        assert_eq!(formatted(h2_title), h2_title);

        set_test_github_repo(Some("owner".to_string()), Some("repo".to_string()));
        let input = "# Changelog

[Unreleased]: https://example.com/stale

## [Unreleased]

- thing

## [1.0.0]

- initial
";
        let expected = "# Changelog

## [Unreleased]

- thing

## [1.0.0]

- initial

[Unreleased]: https://github.com/owner/repo/compare/v1.0.0...HEAD
[1.0.0]: https://github.com/owner/repo/releases/tag/v1.0.0
";
        assert_eq!(formatted(input), expected);
    }

    #[test]
    fn test_fmt_refuses_unsafe_rewrites() {
        let cases = [
            (
                "managed definition with its title on the next line",
                Some(("owner".to_string(), "repo".to_string())),
                "# Changelog\n\n## [Unreleased]\n\n- thing\n\n[Unreleased]: https://example.com/compare/v1.0.0...HEAD\n  \"Title\"\n",
            ),
            (
                "managed definition whose title continues on the next line",
                Some(("owner".to_string(), "repo".to_string())),
                "# Changelog\n\n## [Unreleased]\n\n- thing\n\n[Unreleased]: https://example.com/compare/v1.0.0...HEAD \"Unreleased\nchanges\"\n",
            ),
            (
                "multi-line managed definition",
                Some(("owner".to_string(), "repo".to_string())),
                "# Changelog\n\n## [Unreleased]\n\n- thing\n\n[Unreleased]:\n  https://example.com/compare/v1.0.0...HEAD\n",
            ),
        ];
        for (name, github, input) in cases {
            let (owner, repo) = github.unzip();
            set_test_github_repo(owner, repo);
            let (_dir, changelog) = changelog_in_temp_dir(input);
            assert!(changelog.fmt().is_err(), "expected an error for: {name}");
            assert_eq!(
                fs::read_to_string(&changelog.path).unwrap(),
                input,
                "file changed for: {name}"
            );
        }
    }
}
