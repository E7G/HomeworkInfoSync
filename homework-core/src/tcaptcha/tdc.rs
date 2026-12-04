//! TDC.js fingerprint generation in rquickjs.
//! The VM needs a larger stack than Windows' default thread stack.
use crate::tcaptcha::CaptchaError;

const SHIM: &str = include_str!("data/shim.js");
const CANVAS_FP: &str = include_str!("data/canvas_fp.txt");

#[derive(Debug, Clone)]
pub struct Fingerprint {
    pub collect: String,
    pub eks: String,
}

/// Generate collect / eks on an isolated large-stack thread.
pub fn collect(tdc_src: &str) -> Result<Fingerprint, CaptchaError> {
    let src = tdc_src.to_string();
    let handle = std::thread::Builder::new()
        .name("tdc-vm".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || run_vm(&src))
        .map_err(|e| CaptchaError::Solve(format!("线程创建: {e}")))?;
    handle
        .join()
        .map_err(|_| CaptchaError::Solve("TDC 线程 panic".into()))?
}

fn run_vm(tdc_src: &str) -> Result<Fingerprint, CaptchaError> {
    use rquickjs::{Context, Runtime};

    let rt = Runtime::new().map_err(|e| CaptchaError::Solve(format!("runtime: {e}")))?;
    let ctx = Context::full(&rt).map_err(|e| CaptchaError::Solve(format!("context: {e}")))?;

    ctx.with(|ctx| {
        let shim = SHIM.replace("__CANVAS_FP__", CANVAS_FP.trim());
        ctx.eval::<(), _>(shim.as_str())
            .map_err(|e| CaptchaError::Solve(format!("shim: {e}")))?;

        // Capture the original JS exception. QuickJS otherwise reports only a
        // generic exception through the Rust error display.
        let wrapped = format!(
            "try {{\n{tdc_src}\n}} catch (e) {{\n  globalThis.__tdc_error = String(e) + '\\n' + (e && e.stack ? e.stack : '');\n}}"
        );
        ctx.eval::<(), _>(wrapped.as_str()).map_err(|e| {
            let head: String = tdc_src.chars().take(180).collect();
            CaptchaError::Solve(format!("tdc.js eval: {e}; source_len={}; source_head={head:?}", tdc_src.len()))
        })?;
        let js_error: String = ctx
            .eval("String(globalThis.__tdc_error || '')")
            .unwrap_or_default();
        if !js_error.is_empty() {
            return Err(CaptchaError::Solve(format!("TDC JS exception: {js_error}")));
        }

        // Dispatch a short, plausible mouse path before asking TDC for data.
        let _: () = ctx
            .eval("if(typeof __dispatchTrajectory==='function')__dispatchTrajectory([[420,260],[430,270],[448,56]])")
            .unwrap_or(());

        let collect: String = ctx
            .eval("typeof window.TDC.getData==='function'?String(window.TDC.getData(true)):''")
            .map_err(|e| CaptchaError::Solve(format!("getData: {e}")))?;
        let eks: String = ctx
            .eval("typeof window.TDC.getInfo==='function'?(function(){var i=window.TDC.getInfo();return i&&(i.info||i.eks)||''})():''")
            .unwrap_or_default();

        if collect.is_empty() {
            return Err(CaptchaError::Solve("collect 为空".into()));
        }
        Ok(Fingerprint { collect, eks })
    })
}
