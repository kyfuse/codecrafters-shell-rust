use anyhow::{Result, anyhow};
use std::collections::HashMap;
use std::env;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process;
use std::rc::Rc;
use std::str;

/// Action for the REPL to perform.
#[derive(Debug, PartialEq)]
enum Action {
    Continue,
    Exit,
}

fn main() -> Result<()> {
    let mut buf_in = BufReader::new(io::stdin());
    let mut buf_out = io::stdout();
    loop {
        // Read
        print!("{}", create_prompt());
        io::stdout().flush()?;

        let Some(command) = read_line_from_buffer(&mut buf_in)? else {
            // Reached EOF; exit
            process::exit(0);
        };

        // Eval
        let result = eval(&command, &mut buf_out);
        match result {
            Err(err) => write_to_buffer(&mut buf_out, err.to_string())?,
            Ok(Action::Exit) => process::exit(0),
            Ok(Action::Continue) => {}
        };
    }
}

/// Creates a terminal prompt.
fn create_prompt() -> String {
    "$ ".to_string()
}

/// Trims the end of the line being read.
fn read_line_from_buffer(buf: &mut impl BufRead) -> Result<Option<String>> {
    let mut line = String::new();
    let bytes_read = buf.read_line(&mut line)?;
    match bytes_read {
        0 => Ok(None),
        _ => Ok(Some(line.trim_end().to_string())),
    }
}

/// Represents a command that can be executed.
#[derive(Clone)]
enum Command {
    Builtin {
        execute: Rc<dyn Fn(&[&str], &mut dyn Write) -> Result<Action>>,
    },
    Executable {
        name: String,
        path: PathBuf
    },
    Invalid
}

impl Command {
    fn builtin(execute: Rc<dyn Fn(&[&str], &mut dyn Write) -> Result<Action>>) -> Command {
        Command::Builtin { execute }
    }

    /// Returns an immutable smart pointer (reference-counted) to a function for this command.
    fn from_name(command_name: &str) -> Command {
        let mut builtin_by_name: HashMap<&str, Command> = HashMap::new();
        builtin_by_name.insert("echo", Command::builtin(Rc::new(execute_echo)));
        builtin_by_name.insert("exit", Command::builtin(Rc::new(execute_exit)));
        builtin_by_name.insert("type", Command::builtin(Rc::new(execute_type)));
        builtin_by_name.insert("pwd", Command::builtin(Rc::new(execute_pwd)));
        builtin_by_name.insert("cd", Command::builtin(Rc::new(execute_cd)));

        if let Some(builtin_command) = builtin_by_name.get(command_name) {
            return builtin_command.clone()
        }

        if let Some(executable_command) = check_executable_path(command_name) {
            return executable_command
        }

        Command::Invalid
    }

    /// Executes this command with the given arguments and output buffer. Returns the next action a REPL should take.
    fn execute(&self, args: &[&str], buf_out: &mut dyn Write) -> Result<Action> {
        match self {
            Command::Builtin { execute } => execute(&args, buf_out),
            Command::Executable { name, path: _ } => {
                process::Command::new(name).args(&args[1..]).spawn()?.wait()?;
                Ok(Action::Continue)
            }
            Command::Invalid => {
                let &command_name = args.get(0).ok_or_else(|| anyhow!("expected an arg"))?;
                write_to_buffer(buf_out, format!("{command_name}: command not found\n"))?;
                Ok(Action::Continue)
            }
        }
    }
}

/// Returns an executable command if the program exists in PATH.
fn check_executable_path(command_name: &str) -> Option<Command> {
    // TODO: Consider handling raw paths (e.g. /usr/bin/python3).
    let path_dirs: Vec<PathBuf> = parse_path_env()
        .into_iter()
        .filter(|path_dir| path_dir.is_dir())
        .collect();

    for path_dir in path_dirs.iter() {
        let Ok(command_path) = path_dir.join(command_name).canonicalize() else { continue };
        if !command_path.is_file() { continue; }
        let Ok(metadata) = command_path.metadata() else { continue };
        // Executable iff at least one executable bit is set
        if metadata.permissions().mode() & 0o111 == 0 { continue };

        return Some(Command::Executable {
            name: command_name.to_string(),
            path: command_path
        });
    }
    None
}

/// Parses the PATH environment variable into a list of directories.
fn parse_path_env() -> Vec<PathBuf> {
    match env::var_os("PATH") {
        Some(paths) => env::split_paths(&paths).collect(),
        None => Vec::new()
    }
}

/// Executes the given `raw_command`. Returns the action to perform next.
fn eval(raw_command: &str, buf_out: &mut impl Write) -> Result<Action> {
    let args: Vec<String> = parse_command(raw_command)?;
    let Some(command_name) = args.get(0) else {
        return Ok(Action::Continue);
    };

    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_ref()).collect();
    Command::from_name(&command_name).execute(&arg_refs, buf_out)
}

#[derive(Debug)]
enum ParseState {
    Default,
    InWhitespace,
    InSingleQuotes,
}

enum ParsedChar {
    Char(char),
    Literal(char),
}

/// Parses the provided command into a list of arguments.
/// 
/// Handles single quotes and home directory expansion.
fn parse_command(raw_command: &str) -> Result<Vec<String>> {
    let mut state = ParseState::Default;
    let mut parsed_args: Vec<String> = Vec::new();
    let mut curr_arg: Vec<ParsedChar> = Vec::new();
    for c in raw_command.trim().chars() {
        match state {
            ParseState::Default | ParseState::InWhitespace if c == '\'' => {
                // Start of single quotes
                state = ParseState::InSingleQuotes;
            }
            ParseState::InSingleQuotes if c == '\'' => {
                // End of single quotes
                state = ParseState::Default;
            }

            ParseState::Default if c.is_whitespace() => {
                // Start of whitespace
                state = ParseState::InWhitespace;
                parsed_args.push(parse_arg(&curr_arg, true)?);
                curr_arg.clear();
            }
            ParseState::InWhitespace if !c.is_whitespace() => {
                // End of whitespace
                state = ParseState::Default;
                curr_arg.push(ParsedChar::Char(c));
            }
            ParseState::InWhitespace => {}

            ParseState::Default => {
                curr_arg.push(ParsedChar::Char(c));
            }
            ParseState::InSingleQuotes => {
                curr_arg.push(ParsedChar::Literal(c));
            }
        }
    }

    // Add trailing arg
    if !curr_arg.is_empty() {
        parsed_args.push(parse_arg(&curr_arg, true)?);
        curr_arg.clear();
    }

    Ok(parsed_args)
}

/// Parses a single argument.
/// 
/// Handles single quotes and home directory expansion.
fn parse_arg(raw_arg: &[ParsedChar], expand_home_dir: bool) -> Result<String> {
    // Home directory case
    if expand_home_dir {
        match raw_arg {
            [ParsedChar::Char('~')] => {
                return get_home_dir_string();
            }
            [ParsedChar::Char('~'), ParsedChar::Char('/'), ..] | [ParsedChar::Char('~'), ParsedChar::Literal('/'), ..] => {
                let home_dir_str = get_home_dir_string()?;
                let remaining_str = parse_arg(&raw_arg[1..], false)?;
                return Ok(home_dir_str + &remaining_str);
            },
            _ => {}
        };
    }
    Ok(raw_arg.iter().flat_map(|c| match c {
        ParsedChar::Char(c) => vec![*c],
        ParsedChar::Literal(c) => vec![*c],
    }).collect())
}

/// Returns the home dir as a string, or an error for a missing home dir and/or errors.
fn get_home_dir_string() -> Result<String> {
    let Some(home_dir) = env::home_dir() else {
        anyhow::bail!("no home dir found")
    };
    let home_dir = home_dir.canonicalize()?;
    let home_dir_str = home_dir
        .into_os_string()
        .into_string()
        .map_err(|e| anyhow::anyhow!("could not convert to string: {}", e.display()))?;
    Ok(home_dir_str)
}

/// Echoes the given arguments to stdout.
fn execute_echo(args: &[&str], buf_out: &mut dyn Write) -> Result<Action> {
    write_to_buffer(buf_out, format!("{}\n", args[1..].join(" ")))?;
    Ok(Action::Continue)
}

/// Exits the shell.
fn execute_exit(_args: &[&str], _buf_out: &mut dyn Write) -> Result<Action> {
    Ok(Action::Exit)
}

/// Outputs the type of each provided command (a shell builtin, executable, or not found).
fn execute_type(args: &[&str], buf_out: &mut dyn Write) -> Result<Action> {
    for &command_name in args[1..].iter() {
        let msg = match Command::from_name(command_name) {
            Command::Builtin { execute: _ } => format!("{command_name} is a shell builtin\n"),
            Command::Executable { name: _, path } => format!("{command_name} is {}\n", path.display()),
            Command::Invalid => format!("{command_name}: not found\n"),
        };
        write_to_buffer(buf_out, msg)?;
    }
    Ok(Action::Continue)
}

/// Prints the current working directory.
fn execute_pwd(_args: &[&str], buf_out: &mut dyn Write) -> Result<Action> {
    let cwd = env::current_dir()?.canonicalize()?;
    write_to_buffer(buf_out, format!("{}\n", cwd.display()))?;
    Ok(Action::Continue)
}

/// Changes to the directory given by the first argument. Prints an error if the directory is not found.
fn execute_cd(args: &[&str], buf_out: &mut dyn Write) -> Result<Action> {
    let Some(&path_str) = args.get(1) else {
        return Ok(Action::Continue);
    };

    let path = PathBuf::from(path_str);
    if !path.is_dir() {
        write_to_buffer(buf_out, format!("cd: {}: No such file or directory\n", path.display()))?;
        return Ok(Action::Continue);
    }
    
    env::set_current_dir(path)?;
    Ok(Action::Continue)
}

fn write_to_buffer(buf_out: &mut dyn Write, msg: impl AsRef<str>) -> Result<()> {
    buf_out.write(msg.as_ref().as_bytes())?;
    Ok(())
}

// TODO: Remove the need for serial tests.
#[cfg(test)]
mod tests {
    use serial_test::serial;
    use std::env;
    use std::fs::{File, Permissions, self};
    use tempfile;
    use super::*;

    /// Runs at the end of tests that require environment cleanup.
    struct CleanupEnv {
        orig_working_dir: PathBuf
    }

    impl CleanupEnv {
        fn new() -> Result<Self> {
            Ok(Self {
                orig_working_dir: env::current_dir()?
            })
        }
    }

    impl Drop for CleanupEnv {
        fn drop(&mut self) {
            println!("Cleanup: Resetting cwd to {}", self.orig_working_dir.display());
            env::set_current_dir(&self.orig_working_dir).unwrap()
        }
    }

    #[test]
    fn create_prompt_works() {
        assert_eq!(create_prompt(), "$ ");
    }

    // ========== Read tests ==========

    #[test]
    fn read_line_from_buffer_strips_trailing_whitespace() -> Result<()> {
        let mut buf = BufReader::new(" hi !  \n".as_bytes());
        assert_eq!(read_line_from_buffer(&mut buf)?, Some(" hi !".to_string()));
        Ok(())
    }

    #[test]
    fn read_line_from_buffer_handles_multiple_reads_and_eof() -> Result<()> {
        let mut buf = BufReader::new("hello\n world\n\n".as_bytes());
        assert_eq!(read_line_from_buffer(&mut buf)?, Some("hello".to_string()));
        assert_eq!(read_line_from_buffer(&mut buf)?, Some(" world".to_string()));
        assert_eq!(read_line_from_buffer(&mut buf)?, Some("".to_string()));
        assert_eq!(read_line_from_buffer(&mut buf)?, None);
        Ok(())
    }

    // ========== Eval tests ==========

    #[test]
    #[serial]
    fn eval_handles_executable() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let filepath = temp.path().join("my_executable");
        let file = File::create(&filepath)?;
        file.set_permissions(Permissions::from_mode(0o777))?;

        unsafe {
            env::set_var("PATH", temp.path());
        }

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("my_executable", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "");
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    fn eval_handles_invalid_command() -> Result<()> {
        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("abacadabra", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "abacadabra: command not found\n");
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    fn eval_echo_empty() -> Result<()> {
        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("echo", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "\n");
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    fn eval_echo_args() -> Result<()> {
        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("echo  hello     world  !  ", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "hello world !\n");
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    fn eval_exit() -> Result<()> {
        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("exit", &mut buf_out)?;
        assert!(buf_out.is_empty());
        assert_eq!(result, Action::Exit);
        Ok(())
    }

    #[test]
    fn eval_type_empty() -> Result<()> {
        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("type", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "");
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    fn eval_type_builtins() -> Result<()> {
        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("type echo type", &mut buf_out)?;
        assert_eq!(
            str::from_utf8(&buf_out)?,
            "echo is a shell builtin\ntype is a shell builtin\n"
        );
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    #[serial]
    fn eval_type_executable() -> Result<()> {
        let temp1 = tempfile::tempdir()?;
        let filepath1 = temp1.path().join("hello123");
        let file1 = File::create(&filepath1)?;
        file1.set_permissions(Permissions::from_mode(0o744))?;

        let temp2 = tempfile::tempdir()?;
        let filepath2 = temp2.path().join("world123");
        let file2 = File::create(&filepath2)?;
        file2.set_permissions(Permissions::from_mode(0o610))?;

        let filepath3 = temp2.path().join("not_executable");
        let file3 = File::create(&filepath3)?;
        file3.set_permissions(Permissions::from_mode(0o644))?;

        unsafe {
            env::set_var("PATH", env::join_paths([temp1.path(), temp2.path()])?);
        }

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("type hello123 world123 not_executable", &mut buf_out)?;
        assert_eq!(
            str::from_utf8(&buf_out)?,
            format!(
                "hello123 is {}\nworld123 is {}\nnot_executable: not found\n",
                filepath1.canonicalize()?.display(),
                filepath2.canonicalize()?.display(),
            )
        );
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    #[serial]
    fn eval_type_mixed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let filepath = temp.path().join("my_executable");
        let file = File::create(&filepath)?;
        file.set_permissions(Permissions::from_mode(0o777))?;

        unsafe {
            env::set_var("PATH", temp.path());
        }

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("type abacadabra my_executable exit 123456789", &mut buf_out)?;
        assert_eq!(
            str::from_utf8(&buf_out)?,
            format!(
                "abacadabra: not found\nmy_executable is {}\nexit is a shell builtin\n123456789: not found\n",
                filepath.canonicalize()?.display()
            )
        );
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    #[serial]
    fn eval_pwd() -> Result<()> {
        let _cleanup_env = CleanupEnv::new()?;
        let temp = tempfile::tempdir()?;
        env::set_current_dir(temp.path())?;

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("pwd", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, format!("{}\n", temp.path().canonicalize()?.display()));
        assert_eq!(result, Action::Continue);

        Ok(())
    }

    #[test]
    #[serial]
    fn eval_cd_existing_absolute_path() -> Result<()> {
        let _cleanup_env = CleanupEnv::new()?;
        let temp = tempfile::tempdir()?;
        let path = temp.path().canonicalize()?;

        let mut buf_out: Vec<u8> = Vec::new();
        let cmd = format!("cd {}", path.display());
        let result = eval(cmd.as_str(), &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "");
        assert_eq!(result, Action::Continue);
        assert_eq!(env::current_dir()?, path);
        Ok(())
    }

    #[test]
    #[serial]
    fn eval_cd_missing_absolute_path() -> Result<()> {
        let _cleanup_env = CleanupEnv::new()?;
        let orig_working_dir = env::current_dir()?;
        let temp = tempfile::tempdir()?;
        let path = temp.path().canonicalize()?.join("missing");

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval(format!("cd {}", path.display()).as_str(), &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, format!("cd: {}: No such file or directory\n", path.display()));
        assert_eq!(result, Action::Continue);
        assert_eq!(env::current_dir()?, orig_working_dir);
        Ok(())
    }

    #[test]
    #[serial]
    fn eval_cd_relative_paths() -> Result<()> {
        let _cleanup_env = CleanupEnv::new()?;
        let temp = tempfile::tempdir()?;
        env::set_current_dir(temp.path())?;

        let path_subdir = temp.path().join("sub");
        let path_subsubdir = path_subdir.join("dir");
        fs::create_dir(&path_subdir)?;
        fs::create_dir(&path_subsubdir)?;

        let mut buf_out1: Vec<u8> = Vec::new();
        let result1 = eval("cd sub/dir", &mut buf_out1)?;
        assert_eq!(str::from_utf8(&buf_out1)?, "");
        assert_eq!(result1, Action::Continue);
        assert_eq!(env::current_dir()?, path_subsubdir.canonicalize()?);

        let mut buf_out2: Vec<u8> = Vec::new();
        let result2 = eval("cd ..", &mut buf_out2)?;
        assert_eq!(str::from_utf8(&buf_out2)?, "");
        assert_eq!(result2, Action::Continue);
        assert_eq!(env::current_dir()?, path_subdir.canonicalize()?);

        let mut buf_out3: Vec<u8> = Vec::new();
        let result3 = eval("cd sub/missing", &mut buf_out3)?;
        assert_eq!(str::from_utf8(&buf_out3)?, "cd: sub/missing: No such file or directory\n");
        assert_eq!(result3, Action::Continue);
        assert_eq!(env::current_dir()?, path_subdir.canonicalize()?);

        Ok(())
    }

    #[test]
    #[serial]
    fn eval_cd_home_dir() -> Result<()> {
        let _cleanup_env = CleanupEnv::new()?;
        let temp = tempfile::tempdir()?;

        let path_subdir = temp.path().join("sub");
        let path_subsubdir = path_subdir.join("dir");
        fs::create_dir(&path_subdir)?;
        fs::create_dir(&path_subsubdir)?;

        unsafe {
            env::set_var("HOME", &path_subdir);
        }

        let mut buf_out1: Vec<u8> = Vec::new();
        let result1 = eval("cd ~", &mut buf_out1)?;
        assert_eq!(str::from_utf8(&buf_out1)?, "");
        assert_eq!(result1, Action::Continue);
        assert_eq!(env::current_dir()?, path_subdir.canonicalize()?);

        let mut buf_out2: Vec<u8> = Vec::new();
        let result2 = eval("cd ~/dir", &mut buf_out2)?;
        assert_eq!(str::from_utf8(&buf_out2)?, "");
        assert_eq!(result2, Action::Continue);
        assert_eq!(env::current_dir()?, path_subsubdir.canonicalize()?);

        let mut buf_out3: Vec<u8> = Vec::new();
        let result3 = eval("cd ~dir", &mut buf_out3)?;
        assert_eq!(str::from_utf8(&buf_out3)?, "cd: ~dir: No such file or directory\n");
        assert_eq!(result3, Action::Continue);
        assert_eq!(env::current_dir()?, path_subsubdir.canonicalize()?);

        let path_missing = path_subdir.canonicalize()?.join("missing");
        let mut buf_out4: Vec<u8> = Vec::new();
        let result4 = eval("cd ~/missing", &mut buf_out4)?;
        assert_eq!(str::from_utf8(&buf_out4)?, format!("cd: {}: No such file or directory\n", path_missing.display()));
        assert_eq!(result4, Action::Continue);
        assert_eq!(env::current_dir()?, path_subsubdir.canonicalize()?);
        Ok(())
    }

    #[test]
    #[serial]
    fn eval_echo_home_dir() -> Result<()> {
        let _cleanup_env = CleanupEnv::new()?;
        let temp = tempfile::tempdir()?;

        let path_subdir = temp.path().join("sub");
        fs::create_dir(&path_subdir)?;

        unsafe {
            env::set_var("HOME", &path_subdir);
        }

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("echo ~", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, format!("{}\n", path_subdir.canonicalize()?.display()));
        assert_eq!(result, Action::Continue);
        Ok(())
    }

    #[test]
    fn eval_echo_single_quotes() -> Result<()> {
        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("echo 'hello    world'", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "hello    world\n");
        assert_eq!(result, Action::Continue);

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("echo 'hello''world'", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "helloworld\n");
        assert_eq!(result, Action::Continue);

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("echo hello''world", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "helloworld\n");
        assert_eq!(result, Action::Continue);

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("echo '~'", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, "~\n");
        assert_eq!(result, Action::Continue);

        Ok(())
    }

    #[test]
    #[serial]
    fn eval_type_single_quotes() -> Result<()> {
        let _cleanup_env = CleanupEnv::new()?;
        let temp = tempfile::tempdir()?;
        let path_subdir = temp.path().join("a sub dir");
        fs::create_dir(&path_subdir)?;

        let filepath1 = path_subdir.join("file 1");
        let file1 = File::create(&filepath1)?;
        file1.set_permissions(Permissions::from_mode(0o777))?;
        let filepath1 = filepath1.canonicalize()?;

        let filepath2 = path_subdir.join("file 2");
        let file2 = File::create(&filepath2)?;
        file2.set_permissions(Permissions::from_mode(0o777))?;
        let filepath2 = filepath2.canonicalize()?;

        unsafe {
            env::set_var("PATH", temp.path());
        }

        let mut buf_out: Vec<u8> = Vec::new();
        let result = eval("type 'a sub dir/file 1' '''a sub'' dir/file ''2'", &mut buf_out)?;
        assert_eq!(str::from_utf8(&buf_out)?, format!("a sub dir/file 1 is {}\na sub dir/file 2 is {}\n", filepath1.display(), filepath2.display()));
        assert_eq!(result, Action::Continue);
        Ok(())
    }
}
