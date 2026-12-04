fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    match mode.as_str() {
        "--solve" => {
            let started = std::time::Instant::now();
            let last = std::cell::Cell::new(std::time::Instant::now());
            let result = homework_core::tcaptcha::solve_with_progress(&|stage| {
                let now = std::time::Instant::now();
                eprintln!("[total={}ms delta={}ms] {}", started.elapsed().as_millis(), (now - last.get()).as_millis(), stage);
                last.set(now);
            });
            match result {
                Ok(ticket) => println!(
                "CAPTCHA_OK ticket_len={} randstr_len={}",
                ticket.ticket.len(),
                ticket.randstr.len()
            ),
                Err(e) => {
                    eprintln!("CAPTCHA_ERR {e}");
                    std::process::exit(1);
                }
            }
        }
        "--login-probe" => {
            match homework_core::tcaptcha::login_password("__probe__", "__probe_pass__") {
                Ok(result) => println!(
                    "LOGIN_PROBE success={} status_code={} msg={}",
                    result.success, result.status_code, result.msg
                ),
                Err(e) => {
                    eprintln!("LOGIN_PROBE_ERR {e}");
                    std::process::exit(1);
                }
            }
        }
        "--login" => {
            let user = std::env::args().nth(2).unwrap_or_default();
            let pass = std::env::args().nth(3).unwrap_or_default();
            match homework_core::tcaptcha::login_password(&user, &pass) {
                Ok(r) => println!(
                    "LOGIN_OK success={} status_code={} msg={} csrftoken_len={} sessionid_len={}",
                    r.success, r.status_code, r.msg, r.csrftoken.len(), r.sessionid.len()
                ),
                Err(e) => {
                    eprintln!("LOGIN_ERR {e}");
                    std::process::exit(1);
                }
            }
        }
        _ => match homework_core::tcaptcha::rsa_encrypt_password("test123") {
            Ok(s) => println!("RSA_OK len={}", s.len()),
            Err(e) => {
                eprintln!("RSA_ERR {e}");
                std::process::exit(1);
            }
        },
    }
}
