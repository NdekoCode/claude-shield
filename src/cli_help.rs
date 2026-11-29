//! Help and usage texts in argparse's layout. Edit the help and the usage of a command together.

pub const TOP_HELP: &str = r#"usage: claude-shield [-h] [--version] <command> ...

Token-saving guardrails and multi-session orchestration for Claude Code.

positional arguments:
  <command>
    install        install or repair claude-shield for this user
    uninstall      remove claude-shield and put your settings back
    update         update claude-shield from its source checkout
    init           analyze this project now (sessions do it on their own)
    run            plan, approve, then build in short fresh sessions
    quick          small task on the cheapest model, no plan
    go             build the existing .claude-shield/PLAN.md
    resume         continue from .claude-shield/HANDOFF.md or the open plan
    ship           review local changes, then tell you to type /ship
    done           archive the task memory and tidy up
    epic           open or close an epic that spans several tasks
    profile        show or switch the quota profile
    doctor         check the install and show where tokens leak
    prune          hide the MCP tools this repository never uses
    facts          list the command spellings learned in this repository
    savings        show what claude-shield saved, as an estimate
    shell-init     print the opt-in `claude "task"` shell function
    cowork-plugin  build the shield plugin that brings the rules to Cowork

options:
  -h, --help    show this help message and exit
  --version     show program's version number and exit
"#;
pub const TOP_USAGE: &str = r#"usage: claude-shield [-h] [--version] <command> ...
"#;

pub fn command_texts(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "install" => Some((r#"usage: claude-shield install [-h] [--no-tools | --with-tools]
                             [--profile PROFILE] [--source SOURCE]

options:
  -h, --help         show this help message and exit
  --no-tools         do not install rtk, graphify, caveman or TokenEconomizer
  --with-tools       install them without asking, except TokenEconomizer,
                     which needs a typed yes (with neither flag, the install
                     asks about each one, or adds none with no terminal)
  --profile PROFILE  profile to apply (forces its model settings)
  --source SOURCE    checkout to update from (default: the recorded one)
"#, r#"usage: claude-shield install [-h] [--no-tools | --with-tools]
                             [--profile PROFILE] [--source SOURCE]
"#)),
        "uninstall" => Some((r#"usage: claude-shield uninstall [-h] [--purge]

options:
  -h, --help  show this help message and exit
  --purge     also delete ~/.claude-shield (config, backups, savings history),
              except a TokenEconomizer clone Claude Code still reads
"#, r#"usage: claude-shield uninstall [-h] [--purge]
"#)),
        "update" => Some((r#"usage: claude-shield update [-h] [--tools]

options:
  -h, --help  show this help message and exit
  --tools     also update graphify and caveman, move TokenEconomizer to its
              pin when claude-shield installed it, and say where rtk stands
"#, r#"usage: claude-shield update [-h] [--tools]
"#)),
        "init" => Some((r#"usage: claude-shield init [-h] [path]

positional arguments:
  path

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield init [-h] [path]
"#)),
        "run" => Some((r#"usage: claude-shield run [-h] [--yes] [--plan] task [task ...]

positional arguments:
  task

options:
  -h, --help  show this help message and exit
  --yes       approve the plan without asking
  --plan      always plan, even for a small task
"#, r#"usage: claude-shield run [-h] [--yes] [--plan] task [task ...]
"#)),
        "quick" => Some((r#"usage: claude-shield quick [-h] task [task ...]

positional arguments:
  task

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield quick [-h] task [task ...]
"#)),
        "go" => Some((r#"usage: claude-shield go [-h]

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield go [-h]
"#)),
        "resume" => Some((r#"usage: claude-shield resume [-h]

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield resume [-h]
"#)),
        "ship" => Some((r#"usage: claude-shield ship [-h]

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield ship [-h]
"#)),
        "done" => Some((r#"usage: claude-shield done [-h] [--force]

options:
  -h, --help  show this help message and exit
  --force     archive even if the plan has open steps
"#, r#"usage: claude-shield done [-h] [--force]
"#)),
        "epic" => Some((r#"usage: claude-shield epic [-h] [--close] [--run] [--yes] [key] [title ...]

positional arguments:
  key         epic key, for example PROJ-142
  title

options:
  -h, --help  show this help message and exit
  --close
  --run       run the open tasks of EPIC.md's task list, one after another
  --yes       with --run: build every plan without asking
"#, r#"usage: claude-shield epic [-h] [--close] [--run] [--yes] [key] [title ...]
"#)),
        "profile" => Some((r#"usage: claude-shield profile [-h] [name]

positional arguments:
  name

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield profile [-h] [name]
"#)),
        "doctor" => Some((r#"usage: claude-shield doctor [-h]

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield doctor [-h]
"#)),
        "prune" => Some((r#"usage: claude-shield prune [-h] [--all] [action] [rule ...]

positional arguments:
  action      apply: hide the proposed tools now; restore: give hidden tools
              back, never to be proposed again here (none: show what is
              hidden and what is proposed)
  rule        with restore: the rules to give back (default: every rule
              claude-shield wrote in this repository)

options:
  -h, --help  show this help message and exit
  --all       with restore: give back every rule, in every repository
"#, r#"usage: claude-shield prune [-h] [--all] [action] [rule ...]
"#)),
        "facts" => Some((r#"usage: claude-shield facts [-h] [action] [number]

positional arguments:
  action      forget: drop a fact for good, never to be learned again here
              (none: list the facts learned in this repository)
  number      with forget: the fact's number in the list

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield facts [-h] [action] [number]
"#)),
        "savings" => Some((r#"usage: claude-shield savings [-h] [--explain] [--days DAYS]

options:
  -h, --help   show this help message and exit
  --explain    say how each estimate is counted
  --days DAYS  how many days back to count (default 7)
"#, r#"usage: claude-shield savings [-h] [--explain] [--days DAYS]
"#)),
        "shell-init" => Some((r#"usage: claude-shield shell-init [-h]

options:
  -h, --help  show this help message and exit
"#, r#"usage: claude-shield shell-init [-h]
"#)),
        "cowork-plugin" => Some((r#"usage: claude-shield cowork-plugin [-h] [--out OUT]

options:
  -h, --help  show this help message and exit
  --out OUT   folder for the plugin folder and its zip (default:
              ~/.claude-shield/cowork)
"#, r#"usage: claude-shield cowork-plugin [-h] [--out OUT]
"#)),
        _ => None,
    }
}
