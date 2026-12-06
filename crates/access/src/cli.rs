//! The two binaries' command lines: `--flag value` pairs, switches, and
//! whatever else is on the line, in order. The same shape as
//! governor_fleet's.

use std::collections::BTreeMap;

pub struct Args {
    flags: BTreeMap<String, String>,
    switches: Vec<String>,
    pub rest: Vec<String>,
}

impl Args {
    /// `switches` are the flags that take no value.
    pub fn parse(args: &[String], switches: &[&str]) -> Result<Args, String> {
        let mut parsed = Args {
            flags: BTreeMap::new(),
            switches: Vec::new(),
            rest: Vec::new(),
        };
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if switches.contains(&arg.as_str()) {
                parsed.switches.push(arg.clone());
            } else if arg.starts_with("--") {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{arg} needs a value"))?;
                if parsed.flags.insert(arg.clone(), value.clone()).is_some() {
                    return Err(format!("{arg} given twice"));
                }
                i += 1;
            } else {
                parsed.rest.push(arg.clone());
            }
            i += 1;
        }
        Ok(parsed)
    }

    pub fn get(&self, flag: &str) -> Result<&str, String> {
        self.flags
            .get(flag)
            .map(String::as_str)
            .ok_or_else(|| format!("{flag} is required"))
    }

    pub fn optional(&self, flag: &str) -> Option<&str> {
        self.flags.get(flag).map(String::as_str)
    }

    pub fn switch(&self, flag: &str) -> bool {
        self.switches.iter().any(|s| s == flag)
    }

    pub fn number(&self, flag: &str) -> Result<Option<u64>, String> {
        self.optional(flag)
            .map(|v| {
                v.parse()
                    .map_err(|_| format!("{flag}: {v} isn't a whole number"))
            })
            .transpose()
    }

    /// Fails on any flag not in `known`, so a typo isn't silently ignored.
    pub fn only(&self, known: &[&str]) -> Result<(), String> {
        match self.flags.keys().find(|f| !known.contains(&f.as_str())) {
            Some(flag) => Err(format!("unknown option {flag}")),
            None => Ok(()),
        }
    }

    /// The one argument that isn't a flag, named `what` in the error.
    pub fn one(&self, what: &str) -> Result<&str, String> {
        match self.rest.as_slice() {
            [one] => Ok(one),
            _ => Err(format!("give {what}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn flags_switches_and_the_rest() {
        let a = Args::parse(&args("DIR --site bench-1 --all 7"), &["--all"]).unwrap();
        assert_eq!(a.get("--site"), Ok("bench-1"));
        assert!(a.switch("--all"));
        assert_eq!(a.rest, ["DIR", "7"]);
        assert!(a.only(&["--site"]).is_ok());
        assert!(a.only(&[]).is_err());
        assert!(Args::parse(&args("--site"), &[]).is_err());
        assert!(Args::parse(&args("--site a --site b"), &[]).is_err());
    }
}
