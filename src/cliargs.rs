//! A small argparse-like parser for the account and session subcommands.
use std::collections::HashMap;

pub struct Parsed {
    pub positional: Vec<String>,
    values: HashMap<String, String>,
    flags: Vec<String>,
}

impl Parsed {
    pub fn value(&self, long: &str) -> Option<&str> {
        self.values.get(long).map(String::as_str)
    }

    pub fn flag(&self, long: &str) -> bool {
        self.flags.iter().any(|f| f == long)
    }
}

pub fn usage_error(prog: &str, message: &str) -> i32 {
    eprintln!("tokencode {prog}: error: {message}");
    2
}

/// `valued` and `switches` list long options, each optionally with a short alias as `"--output|-o"`. Returns the exit
/// code to use on a usage error.
pub fn parse(prog: &str, args: &[String], valued: &[&str], switches: &[&str]) -> Result<Parsed, i32> {
    let names = |spec: &str| spec.split('|').map(str::to_string).collect::<Vec<_>>();
    let lookup = |flag: &str, specs: &[&str]| specs.iter().find(|s| names(s).iter().any(|n| n == flag)).map(|s| names(s)[0].clone());
    let mut parsed = Parsed { positional: vec![], values: HashMap::new(), flags: vec![] };
    let mut rest = args.iter();
    let mut only_positional = false;
    while let Some(arg) = rest.next() {
        if only_positional || !arg.starts_with('-') || arg == "-" {
            parsed.positional.push(arg.clone());
            continue;
        }
        if arg == "--" {
            only_positional = true;
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        if let Some(long) = lookup(&flag, valued) {
            let value = match inline.or_else(|| rest.next().cloned()) {
                Some(v) => v,
                None => return Err(usage_error(prog, &format!("argument {flag}: expected one argument"))),
            };
            parsed.values.insert(long, value);
        } else if let Some(long) = lookup(&flag, switches) {
            parsed.flags.push(long);
        } else {
            return Err(usage_error(prog, &format!("unrecognized arguments: {arg}")));
        }
    }
    Ok(parsed)
}

pub fn choice(prog: &str, name: &str, value: &str, choices: &[&str]) -> Result<(), i32> {
    if choices.contains(&value) {
        return Ok(());
    }
    let list = choices.iter().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(", ");
    Err(usage_error(prog, &format!("argument {name}: invalid choice: '{value}' (choose from {list})")))
}
