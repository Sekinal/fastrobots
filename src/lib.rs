use compact_str::CompactString;
use once_cell::sync::Lazy;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use regex::Regex;
use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Pre-compiled regex for replacing escaped wildcards
static ESCAPED_STAR: Lazy<Regex> = Lazy::new(|| Regex::new(r"\\\*").unwrap());
static ESCAPED_END: Lazy<Regex> = Lazy::new(|| Regex::new(r"\\\$$").unwrap());

/// Represents a single rule (Allow or Disallow)
#[derive(Debug, Clone)]
struct Rule {
    path: CompactString,
    path_bytes: Vec<u8>, // Pre-computed for fast matching
    allowed: bool,
    has_wildcard: bool,
    has_end_anchor: bool,
    /// Compiled regex pattern (lazy - only created when needed)
    pattern: Option<Regex>,
}

impl Rule {
    fn new(path: &str, allowed: bool) -> Self {
        let has_wildcard = path.contains('*');
        let has_end_anchor = path.ends_with('$');

        Rule {
            path: CompactString::from(path),
            path_bytes: path.as_bytes().to_vec(),
            allowed,
            has_wildcard,
            has_end_anchor,
            pattern: None,
        }
    }

    /// Check if this rule matches the given path (fast path using bytes)
    #[inline]
    fn matches(&mut self, path: &str) -> bool {
        // Fast path: no wildcards, simple prefix match using memchr
        if !self.has_wildcard && !self.has_end_anchor {
            return path.as_bytes().starts_with(&self.path_bytes);
        }

        // Need to use regex for wildcard matching
        if self.pattern.is_none() {
            self.pattern = Some(self.compile_pattern());
        }

        self.pattern.as_ref().unwrap().is_match(path)
    }

    /// Pre-compile the regex pattern
    fn precompile(&mut self) {
        if self.pattern.is_none() && (self.has_wildcard || self.has_end_anchor) {
            self.pattern = Some(self.compile_pattern());
        }
    }

    /// Compile the path pattern to a regex
    fn compile_pattern(&self) -> Regex {
        let mut pattern = regex::escape(&self.path);

        // Replace escaped \* with .* for wildcard matching
        pattern = ESCAPED_STAR.replace_all(&pattern, ".*").to_string();

        // Handle end anchor - \$ at the end should become $
        if self.has_end_anchor {
            pattern = ESCAPED_END.replace(&pattern, "$").to_string();
        }

        // Anchor at start
        pattern = format!("^{}", pattern);

        Regex::new(&pattern).unwrap_or_else(|_| Regex::new("^$").unwrap())
    }

    /// Get the effective length for priority sorting (longer = more specific)
    #[inline]
    fn priority_len(&self) -> usize {
        if self.has_wildcard {
            self.path.find('*').unwrap_or(self.path.len())
        } else {
            self.path.len()
        }
    }
}

/// Represents rules for a specific user-agent
#[derive(Debug)]
struct AgentRules {
    rules: Vec<Rule>,
    crawl_delay: Option<f64>,
    sorted: AtomicBool,
}

impl Clone for AgentRules {
    fn clone(&self) -> Self {
        AgentRules {
            rules: self.rules.clone(),
            crawl_delay: self.crawl_delay,
            sorted: AtomicBool::new(self.sorted.load(Ordering::Relaxed)),
        }
    }
}

impl AgentRules {
    fn new() -> Self {
        AgentRules {
            rules: Vec::new(),
            crawl_delay: None,
            sorted: AtomicBool::new(false),
        }
    }

    fn add_rule(&mut self, path: &str, allowed: bool) {
        self.rules.push(Rule::new(path, allowed));
        self.sorted.store(false, Ordering::Relaxed);
    }

    /// Sort rules by path length (longest first) for priority matching
    fn ensure_sorted(&mut self) {
        if !self.sorted.load(Ordering::Relaxed) {
            self.rules
                .sort_by(|a, b| b.priority_len().cmp(&a.priority_len()));
            self.sorted.store(true, Ordering::Relaxed);
        }
    }

    /// Pre-compile all regex patterns
    fn precompile_all(&mut self) {
        for rule in &mut self.rules {
            rule.precompile();
        }
    }

    /// Check if the path is allowed
    fn is_allowed(&mut self, path: &str) -> bool {
        self.ensure_sorted();

        // Find the first (longest/most specific) matching rule
        for rule in &mut self.rules {
            if rule.matches(path) {
                return rule.allowed;
            }
        }

        // No matching rule = allowed
        true
    }
}

/// The main robots.txt parser and checker
#[pyclass]
#[derive(Clone)]
pub struct Robots {
    agents: FxHashMap<CompactString, Arc<std::sync::RwLock<AgentRules>>>,
    sitemaps: Vec<CompactString>,
}

#[pymethods]
impl Robots {
    /// Parse a robots.txt content string
    #[staticmethod]
    fn parse(content: &str) -> PyResult<Self> {
        let mut robots = Robots {
            agents: FxHashMap::default(),
            sitemaps: Vec::new(),
        };

        let mut current_agents: Vec<CompactString> = Vec::new();

        for line in content.lines() {
            let line = line.trim();

            // Skip empty lines and comments
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            // Split on first colon
            let colon_pos = match line.find(':') {
                Some(pos) => pos,
                None => continue,
            };

            let directive = line[..colon_pos].trim().to_lowercase();
            // Strip inline comments from value
            let value_full = line[colon_pos + 1..].trim();
            let value = match value_full.find('#') {
                Some(pos) => value_full[..pos].trim(),
                None => value_full,
            };

            match directive.as_str() {
                "user-agent" => {
                    let agent_name = CompactString::from(value.to_lowercase());

                    // Check if this is a new group
                    if current_agents.is_empty() {
                        current_agents.push(agent_name.clone());
                    } else {
                        // Check if we should start a new group
                        let has_content = current_agents.iter().any(|a| {
                            robots.agents.get(a).map_or(false, |r| {
                                let rules = r.read().unwrap();
                                !rules.rules.is_empty() || rules.crawl_delay.is_some()
                            })
                        });

                        if has_content {
                            current_agents.clear();
                        }
                        current_agents.push(agent_name.clone());
                    }

                    // Ensure agent exists in map
                    robots
                        .agents
                        .entry(agent_name)
                        .or_insert_with(|| Arc::new(std::sync::RwLock::new(AgentRules::new())));
                }
                "allow" => {
                    if value.is_empty() {
                        continue;
                    }
                    for agent in &current_agents {
                        if let Some(rules) = robots.agents.get(agent) {
                            rules.write().unwrap().add_rule(value, true);
                        }
                    }
                }
                "disallow" => {
                    if value.is_empty() {
                        continue;
                    }
                    for agent in &current_agents {
                        if let Some(rules) = robots.agents.get(agent) {
                            rules.write().unwrap().add_rule(value, false);
                        }
                    }
                }
                "crawl-delay" => {
                    if let Ok(delay) = value.parse::<f64>() {
                        for agent in &current_agents {
                            if let Some(rules) = robots.agents.get(agent) {
                                rules.write().unwrap().crawl_delay = Some(delay);
                            }
                        }
                    }
                }
                "sitemap" => {
                    if !value.is_empty() {
                        robots.sitemaps.push(CompactString::from(value));
                    }
                }
                _ => {} // Ignore unknown directives
            }
        }

        Ok(robots)
    }

    /// Parse with pre-compiled regex patterns (faster matching, more memory)
    #[staticmethod]
    fn parse_optimized(content: &str) -> PyResult<Self> {
        let mut robots = Self::parse(content)?;
        robots.precompile_patterns();
        Ok(robots)
    }

    /// Pre-compile all regex patterns for faster matching
    fn precompile_patterns(&mut self) {
        for rules in self.agents.values() {
            rules.write().unwrap().precompile_all();
        }
    }

    /// Check if a path is allowed for a given user-agent
    fn allowed(&self, path: &str, user_agent: &str) -> bool {
        let agent_lower = CompactString::from(user_agent.to_lowercase());

        // Try exact match first
        if let Some(rules) = self.agents.get(&agent_lower) {
            return rules.write().unwrap().is_allowed(path);
        }

        // Try partial match (agent string contains user-agent)
        let wildcard = CompactString::from("*");
        for (name, rules) in &self.agents {
            if name != &wildcard
                && (agent_lower.contains(name.as_str()) || name.contains(agent_lower.as_str()))
            {
                return rules.write().unwrap().is_allowed(path);
            }
        }

        // Fall back to * (wildcard) agent
        if let Some(rules) = self.agents.get(&wildcard) {
            return rules.write().unwrap().is_allowed(path);
        }

        // No rules = allowed
        true
    }

    /// Check multiple paths at once (batch operation)
    fn allowed_batch(&self, paths: Vec<String>, user_agent: &str) -> Vec<bool> {
        let agent_lower = CompactString::from(user_agent.to_lowercase());
        let wildcard = CompactString::from("*");

        // Find the right agent rules once
        let rules_arc = self.agents.get(&agent_lower).or_else(|| {
            // Try partial match
            for (name, rules) in &self.agents {
                if name != &wildcard
                    && (agent_lower.contains(name.as_str()) || name.contains(agent_lower.as_str()))
                {
                    return Some(rules);
                }
            }
            self.agents.get(&wildcard)
        });

        match rules_arc {
            Some(rules) => {
                let mut rules = rules.write().unwrap();
                paths.iter().map(|p| rules.is_allowed(p)).collect()
            }
            None => vec![true; paths.len()], // All allowed if no rules
        }
    }

    /// Get the crawl delay for a user-agent
    fn crawl_delay(&self, user_agent: &str) -> Option<f64> {
        let agent_lower = CompactString::from(user_agent.to_lowercase());
        let wildcard = CompactString::from("*");

        // Try exact match first
        if let Some(rules) = self.agents.get(&agent_lower) {
            let rules = rules.read().unwrap();
            if rules.crawl_delay.is_some() {
                return rules.crawl_delay;
            }
        }

        // Fall back to * agent
        if let Some(rules) = self.agents.get(&wildcard) {
            return rules.read().unwrap().crawl_delay;
        }

        None
    }

    /// Get list of sitemaps
    #[getter]
    fn sitemaps(&self) -> Vec<String> {
        self.sitemaps.iter().map(|s| s.to_string()).collect()
    }

    /// Get list of user-agents defined in the robots.txt
    #[getter]
    fn user_agents(&self) -> Vec<String> {
        self.agents.keys().map(|s| s.to_string()).collect()
    }

    /// Get an Agent object for a specific user-agent
    fn agent(&self, user_agent: &str) -> Agent {
        let agent_lower = CompactString::from(user_agent.to_lowercase());
        let wildcard = CompactString::from("*");

        // Try exact match
        if let Some(rules) = self.agents.get(&agent_lower) {
            return Agent {
                name: user_agent.to_string(),
                rules: Arc::clone(rules),
            };
        }

        // Try partial match
        for (name, rules) in &self.agents {
            if name != &wildcard
                && (agent_lower.contains(name.as_str()) || name.contains(agent_lower.as_str()))
            {
                return Agent {
                    name: user_agent.to_string(),
                    rules: Arc::clone(rules),
                };
            }
        }

        // Fall back to * agent
        if let Some(rules) = self.agents.get(&wildcard) {
            return Agent {
                name: user_agent.to_string(),
                rules: Arc::clone(rules),
            };
        }

        // No matching rules, return empty agent (allows all)
        Agent {
            name: user_agent.to_string(),
            rules: Arc::new(std::sync::RwLock::new(AgentRules::new())),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "Robots(agents={}, sitemaps={})",
            self.agents.len(),
            self.sitemaps.len()
        )
    }
}

/// Represents rules for a specific user-agent
#[pyclass]
#[derive(Clone)]
pub struct Agent {
    name: String,
    rules: Arc<std::sync::RwLock<AgentRules>>,
}

#[pymethods]
impl Agent {
    /// Check if a path is allowed
    fn allowed(&self, path: &str) -> bool {
        self.rules.write().unwrap().is_allowed(path)
    }

    /// Get the crawl delay
    #[getter]
    fn delay(&self) -> Option<f64> {
        self.rules.read().unwrap().crawl_delay
    }

    /// Get the agent name
    #[getter]
    fn name(&self) -> &str {
        &self.name
    }

    fn __repr__(&self) -> String {
        let rules = self.rules.read().unwrap();
        format!(
            "Agent(name='{}', rules={}, delay={:?})",
            self.name,
            rules.rules.len(),
            rules.crawl_delay
        )
    }
}

// ============================================================================
// LINTER
// ============================================================================

/// A single lint issue
#[pyclass]
#[derive(Clone, Debug)]
pub struct LintIssue {
    #[pyo3(get)]
    line: usize,
    #[pyo3(get)]
    code: String,
    #[pyo3(get)]
    message: String,
    #[pyo3(get)]
    severity: String,
}

#[pymethods]
impl LintIssue {
    fn __repr__(&self) -> String {
        format!(
            "LintIssue(line={}, code='{}', severity='{}', message='{}')",
            self.line, self.code, self.severity, self.message
        )
    }
}

/// Result of linting a robots.txt file
#[pyclass]
#[derive(Clone, Debug)]
pub struct LintResult {
    #[pyo3(get)]
    errors: Vec<LintIssue>,
    #[pyo3(get)]
    warnings: Vec<LintIssue>,
    #[pyo3(get)]
    info: Vec<LintIssue>,
}

#[pymethods]
impl LintResult {
    #[getter]
    fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }

    #[getter]
    fn issue_count(&self) -> usize {
        self.errors.len() + self.warnings.len() + self.info.len()
    }

    fn __repr__(&self) -> String {
        format!(
            "LintResult(errors={}, warnings={}, info={})",
            self.errors.len(),
            self.warnings.len(),
            self.info.len()
        )
    }
}

/// Lint a robots.txt content string
#[pyfunction]
#[pyo3(signature = (content, strict = false))]
fn lint(content: &str, strict: bool) -> LintResult {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut info = Vec::new();

    let mut has_user_agent = false;
    let mut has_sitemap = false;
    let mut current_user_agents: Vec<(usize, String)> = Vec::new();
    let mut seen_rules: FxHashMap<String, Vec<(usize, String, bool)>> = FxHashMap::default();
    let mut disallow_all_line: Option<(usize, String)> = None;

    let content_len = content.len();

    // Check file size
    if content_len > 500 * 1024 {
        warnings.push(LintIssue {
            line: 0,
            code: "W001".to_string(),
            message: format!(
                "robots.txt is very large ({} KB), consider simplifying",
                content_len / 1024
            ),
            severity: "warning".to_string(),
        });
    }

    for (line_num, line) in content.lines().enumerate() {
        let line_num = line_num + 1; // 1-indexed
        let line = line.trim();

        // Skip empty lines and comments
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        // Check for colon
        let colon_pos = match line.find(':') {
            Some(pos) => pos,
            None => {
                if strict {
                    errors.push(LintIssue {
                        line: line_num,
                        code: "E001".to_string(),
                        message: "Invalid line format, missing colon".to_string(),
                        severity: "error".to_string(),
                    });
                }
                continue;
            }
        };

        let directive = line[..colon_pos].trim().to_lowercase();
        let value_full = line[colon_pos + 1..].trim();
        let value = match value_full.find('#') {
            Some(pos) => value_full[..pos].trim(),
            None => value_full,
        };

        match directive.as_str() {
            "user-agent" => {
                has_user_agent = true;

                // Check for empty user-agent
                if value.is_empty() {
                    errors.push(LintIssue {
                        line: line_num,
                        code: "E002".to_string(),
                        message: "Empty user-agent value".to_string(),
                        severity: "error".to_string(),
                    });
                } else {
                    // Reset tracking for new group if we have rules
                    if !current_user_agents.is_empty() {
                        let has_rules = current_user_agents.iter().any(|(_, ua)| {
                            seen_rules.get(ua).map_or(false, |r| !r.is_empty())
                        });
                        if has_rules {
                            current_user_agents.clear();
                            disallow_all_line = None;
                        }
                    }
                    current_user_agents.push((line_num, value.to_lowercase()));
                    seen_rules
                        .entry(value.to_lowercase())
                        .or_insert_with(Vec::new);
                }
            }
            "allow" | "disallow" => {
                let is_allow = directive == "allow";

                // Check for rules before user-agent
                if current_user_agents.is_empty() {
                    errors.push(LintIssue {
                        line: line_num,
                        code: "E003".to_string(),
                        message: "Rule without preceding User-agent".to_string(),
                        severity: "error".to_string(),
                    });
                    continue;
                }

                // Check for unreachable rules after Disallow: /
                if let Some((disallow_line, ua)) = &disallow_all_line {
                    if !is_allow {
                        warnings.push(LintIssue {
                            line: line_num,
                            code: "W002".to_string(),
                            message: format!(
                                "Disallow rule after 'Disallow: /' on line {} for {} is unreachable",
                                disallow_line, ua
                            ),
                            severity: "warning".to_string(),
                        });
                    }
                }

                // Track Disallow: /
                if !is_allow && value == "/" {
                    if let Some((_, ua)) = current_user_agents.first() {
                        disallow_all_line = Some((line_num, ua.clone()));
                    }
                }

                // Check for duplicate rules
                for (_, ua) in &current_user_agents {
                    let rules = seen_rules.entry(ua.clone()).or_insert_with(Vec::new);
                    let duplicate = rules
                        .iter()
                        .any(|(_, path, allow)| path == value && *allow == is_allow);
                    if duplicate && !value.is_empty() {
                        warnings.push(LintIssue {
                            line: line_num,
                            code: "W003".to_string(),
                            message: format!("Duplicate {} rule for path '{}'", directive, value),
                            severity: "warning".to_string(),
                        });
                    }
                    rules.push((line_num, value.to_string(), is_allow));
                }

                // Check for invalid wildcard patterns
                if value.contains("**") {
                    warnings.push(LintIssue {
                        line: line_num,
                        code: "W004".to_string(),
                        message: "Double wildcard '**' is redundant, use single '*'".to_string(),
                        severity: "warning".to_string(),
                    });
                }
            }
            "crawl-delay" => {
                // Check for rules before user-agent
                if current_user_agents.is_empty() {
                    errors.push(LintIssue {
                        line: line_num,
                        code: "E003".to_string(),
                        message: "Crawl-delay without preceding User-agent".to_string(),
                        severity: "error".to_string(),
                    });
                    continue;
                }

                // Note: Google ignores crawl-delay
                info.push(LintIssue {
                    line: line_num,
                    code: "I001".to_string(),
                    message: "Crawl-delay is ignored by Google (use Search Console instead)"
                        .to_string(),
                    severity: "info".to_string(),
                });

                // Check for valid number
                match value.parse::<f64>() {
                    Ok(delay) => {
                        if delay > 60.0 {
                            warnings.push(LintIssue {
                                line: line_num,
                                code: "W005".to_string(),
                                message: format!(
                                    "Crawl-delay of {} seconds is very high",
                                    delay
                                ),
                                severity: "warning".to_string(),
                            });
                        }
                        if delay < 0.0 {
                            errors.push(LintIssue {
                                line: line_num,
                                code: "E004".to_string(),
                                message: "Crawl-delay cannot be negative".to_string(),
                                severity: "error".to_string(),
                            });
                        }
                    }
                    Err(_) => {
                        errors.push(LintIssue {
                            line: line_num,
                            code: "E005".to_string(),
                            message: format!("Invalid crawl-delay value: '{}'", value),
                            severity: "error".to_string(),
                        });
                    }
                }
            }
            "sitemap" => {
                has_sitemap = true;

                // Check for valid URL
                if !value.starts_with("http://") && !value.starts_with("https://") {
                    warnings.push(LintIssue {
                        line: line_num,
                        code: "W006".to_string(),
                        message: "Sitemap URL should be absolute (start with http:// or https://)"
                            .to_string(),
                        severity: "warning".to_string(),
                    });
                }
            }
            _ => {
                // Unknown directive
                if strict {
                    info.push(LintIssue {
                        line: line_num,
                        code: "I002".to_string(),
                        message: format!("Unknown directive '{}' will be ignored", directive),
                        severity: "info".to_string(),
                    });
                }
            }
        }
    }

    // Final checks
    if !has_user_agent && !content.trim().is_empty() {
        errors.push(LintIssue {
            line: 0,
            code: "E006".to_string(),
            message: "No User-agent directive found".to_string(),
            severity: "error".to_string(),
        });
    }

    if !has_sitemap {
        info.push(LintIssue {
            line: 0,
            code: "I003".to_string(),
            message: "No Sitemap directive found (recommended for SEO)".to_string(),
            severity: "info".to_string(),
        });
    }

    LintResult {
        errors,
        warnings,
        info,
    }
}

// ============================================================================
// UTILITY FUNCTIONS
// ============================================================================

/// Extract the robots.txt URL from any URL
#[pyfunction]
fn robots_url(url: &str) -> PyResult<String> {
    let parsed = url::Url::parse(url).map_err(|e| PyValueError::new_err(e.to_string()))?;

    let scheme = parsed.scheme();
    let host = parsed
        .host_str()
        .ok_or_else(|| PyValueError::new_err("URL has no host"))?;
    let port = parsed.port();

    let robots_url = if let Some(p) = port {
        format!("{}://{}:{}/robots.txt", scheme, host, p)
    } else {
        format!("{}://{}/robots.txt", scheme, host)
    };

    Ok(robots_url)
}

/// Extract path from a URL
#[pyfunction]
fn url_path(url: &str) -> PyResult<String> {
    let parsed = url::Url::parse(url).map_err(|e| PyValueError::new_err(e.to_string()))?;
    Ok(parsed.path().to_string())
}

/// Python module definition
#[pymodule]
fn _core(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Robots>()?;
    m.add_class::<Agent>()?;
    m.add_class::<LintIssue>()?;
    m.add_class::<LintResult>()?;
    m.add_function(wrap_pyfunction!(robots_url, m)?)?;
    m.add_function(wrap_pyfunction!(url_path, m)?)?;
    m.add_function(wrap_pyfunction!(lint, m)?)?;
    Ok(())
}
