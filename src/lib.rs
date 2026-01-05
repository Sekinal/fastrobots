use once_cell::sync::Lazy;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use regex::Regex;
use std::collections::HashMap;

/// Pre-compiled regex for replacing escaped wildcards
static ESCAPED_STAR: Lazy<Regex> = Lazy::new(|| Regex::new(r"\\\*").unwrap());
static ESCAPED_END: Lazy<Regex> = Lazy::new(|| Regex::new(r"\\\$$").unwrap());

/// Represents a single rule (Allow or Disallow)
#[derive(Debug, Clone)]
struct Rule {
    path: String,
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
            path: path.to_string(),
            allowed,
            has_wildcard,
            has_end_anchor,
            pattern: None,
        }
    }

    /// Check if this rule matches the given path
    fn matches(&mut self, path: &str) -> bool {
        // Fast path: no wildcards, simple prefix match
        if !self.has_wildcard && !self.has_end_anchor {
            return path.starts_with(&self.path);
        }

        // Need to use regex for wildcard matching
        if self.pattern.is_none() {
            self.pattern = Some(self.compile_pattern());
        }

        self.pattern.as_ref().unwrap().is_match(path)
    }

    /// Compile the path pattern to a regex
    fn compile_pattern(&self) -> Regex {
        let mut pattern = regex::escape(&self.path);

        // Replace escaped \* with .* for wildcard matching
        // After escaping, * becomes \*, so we need to replace \* with .*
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
    fn priority_len(&self) -> usize {
        // For wildcards, use the non-wildcard prefix length
        if self.has_wildcard {
            self.path.find('*').unwrap_or(self.path.len())
        } else {
            self.path.len()
        }
    }
}

/// Represents rules for a specific user-agent
#[derive(Debug, Clone)]
struct AgentRules {
    rules: Vec<Rule>,
    crawl_delay: Option<f64>,
    sorted: bool,
}

impl AgentRules {
    fn new() -> Self {
        AgentRules {
            rules: Vec::new(),
            crawl_delay: None,
            sorted: false,
        }
    }

    fn add_rule(&mut self, path: &str, allowed: bool) {
        self.rules.push(Rule::new(path, allowed));
        self.sorted = false;
    }

    /// Sort rules by path length (longest first) for priority matching
    fn sort_rules(&mut self) {
        if !self.sorted {
            self.rules.sort_by(|a, b| b.priority_len().cmp(&a.priority_len()));
            self.sorted = true;
        }
    }

    /// Check if the path is allowed
    fn is_allowed(&mut self, path: &str) -> bool {
        self.sort_rules();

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
    agents: HashMap<String, AgentRules>,
    sitemaps: Vec<String>,
}

#[pymethods]
impl Robots {
    /// Parse a robots.txt content string
    #[staticmethod]
    fn parse(content: &str) -> PyResult<Self> {
        let mut robots = Robots {
            agents: HashMap::new(),
            sitemaps: Vec::new(),
        };

        let mut current_agents: Vec<String> = Vec::new();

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
                    let agent_name = value.to_lowercase();

                    // Check if this is a new group
                    // A new group starts when:
                    // - current_agents is empty, OR
                    // - we've already added rules/crawl-delay to current agents
                    if current_agents.is_empty() {
                        current_agents.push(agent_name.clone());
                    } else {
                        // Check if we should start a new group
                        // (if we've already added rules or crawl-delay to current agents)
                        let has_content = current_agents.iter().any(|a| {
                            robots.agents.get(a).map_or(false, |r| {
                                !r.rules.is_empty() || r.crawl_delay.is_some()
                            })
                        });

                        if has_content {
                            current_agents.clear();
                        }
                        current_agents.push(agent_name.clone());
                    }

                    // Ensure agent exists in map
                    robots.agents.entry(agent_name).or_insert_with(AgentRules::new);
                }
                "allow" => {
                    if value.is_empty() {
                        continue;
                    }
                    for agent in &current_agents {
                        if let Some(rules) = robots.agents.get_mut(agent) {
                            rules.add_rule(value, true);
                        }
                    }
                }
                "disallow" => {
                    // Empty disallow means allow all
                    if value.is_empty() {
                        continue;
                    }
                    for agent in &current_agents {
                        if let Some(rules) = robots.agents.get_mut(agent) {
                            rules.add_rule(value, false);
                        }
                    }
                }
                "crawl-delay" => {
                    if let Ok(delay) = value.parse::<f64>() {
                        for agent in &current_agents {
                            if let Some(rules) = robots.agents.get_mut(agent) {
                                rules.crawl_delay = Some(delay);
                            }
                        }
                    }
                }
                "sitemap" => {
                    if !value.is_empty() {
                        robots.sitemaps.push(value.to_string());
                    }
                }
                _ => {} // Ignore unknown directives
            }
        }

        Ok(robots)
    }

    /// Check if a path is allowed for a given user-agent
    fn allowed(&mut self, path: &str, user_agent: &str) -> bool {
        let agent_lower = user_agent.to_lowercase();

        // Try exact match first
        if let Some(rules) = self.agents.get_mut(&agent_lower) {
            return rules.is_allowed(path);
        }

        // Try partial match (agent string contains user-agent)
        for (name, rules) in &mut self.agents {
            if name != "*" && (agent_lower.contains(name) || name.contains(&agent_lower)) {
                return rules.is_allowed(path);
            }
        }

        // Fall back to * (wildcard) agent
        if let Some(rules) = self.agents.get_mut("*") {
            return rules.is_allowed(path);
        }

        // No rules = allowed
        true
    }

    /// Get the crawl delay for a user-agent
    fn crawl_delay(&self, user_agent: &str) -> Option<f64> {
        let agent_lower = user_agent.to_lowercase();

        // Try exact match first
        if let Some(rules) = self.agents.get(&agent_lower) {
            if rules.crawl_delay.is_some() {
                return rules.crawl_delay;
            }
        }

        // Fall back to * agent
        if let Some(rules) = self.agents.get("*") {
            return rules.crawl_delay;
        }

        None
    }

    /// Get list of sitemaps
    #[getter]
    fn sitemaps(&self) -> Vec<String> {
        self.sitemaps.clone()
    }

    /// Get list of user-agents defined in the robots.txt
    #[getter]
    fn user_agents(&self) -> Vec<String> {
        self.agents.keys().cloned().collect()
    }

    /// Get an Agent object for a specific user-agent
    fn agent(&self, user_agent: &str) -> Agent {
        let agent_lower = user_agent.to_lowercase();

        // Try exact match
        if let Some(rules) = self.agents.get(&agent_lower) {
            return Agent {
                name: user_agent.to_string(),
                rules: rules.clone(),
            };
        }

        // Try partial match
        for (name, rules) in &self.agents {
            if name != "*" && (agent_lower.contains(name) || name.contains(&agent_lower)) {
                return Agent {
                    name: user_agent.to_string(),
                    rules: rules.clone(),
                };
            }
        }

        // Fall back to * agent
        if let Some(rules) = self.agents.get("*") {
            return Agent {
                name: user_agent.to_string(),
                rules: rules.clone(),
            };
        }

        // No matching rules, return empty agent (allows all)
        Agent {
            name: user_agent.to_string(),
            rules: AgentRules::new(),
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
    rules: AgentRules,
}

#[pymethods]
impl Agent {
    /// Check if a path is allowed
    fn allowed(&mut self, path: &str) -> bool {
        self.rules.is_allowed(path)
    }

    /// Get the crawl delay
    #[getter]
    fn delay(&self) -> Option<f64> {
        self.rules.crawl_delay
    }

    /// Get the agent name
    #[getter]
    fn name(&self) -> &str {
        &self.name
    }

    fn __repr__(&self) -> String {
        format!(
            "Agent(name='{}', rules={}, delay={:?})",
            self.name,
            self.rules.rules.len(),
            self.rules.crawl_delay
        )
    }
}

/// Extract the robots.txt URL from any URL
#[pyfunction]
fn robots_url(url: &str) -> PyResult<String> {
    let parsed = url::Url::parse(url).map_err(|e| PyValueError::new_err(e.to_string()))?;

    let scheme = parsed.scheme();
    let host = parsed.host_str().ok_or_else(|| PyValueError::new_err("URL has no host"))?;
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
    m.add_function(wrap_pyfunction!(robots_url, m)?)?;
    m.add_function(wrap_pyfunction!(url_path, m)?)?;
    Ok(())
}
