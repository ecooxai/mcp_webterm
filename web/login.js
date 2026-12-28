(() => {
  "use strict";
  const form = document.getElementById("login-form");
  const input = document.getElementById("password");
  const toggle = document.getElementById("password-toggle");
  const button = document.getElementById("login-submit");
  const label = document.getElementById("submit-label");
  const spinner = button.querySelector(".spinner");
  const error = document.getElementById("login-error");
  const status = document.getElementById("login-status");
  let pending = false;
  const logPath = location.pathname.replace(/\/$/, "");
  const destination = logPath === "/log" || logPath === "/webterm/log" ? logPath : location.pathname.startsWith("/webterm") ? "/webterm/" : logPath === "/wt" ? "/wt" : "/";
  const previewPort = Number(new URLSearchParams(location.search).get("proxyport")) || 0;
  toggle.addEventListener("click", () => {
    const showing = input.type === "text";
    input.type = showing ? "password" : "text";
    toggle.textContent = showing ? "Show" : "Hide";
    toggle.setAttribute("aria-label", showing ? "Show password" : "Hide password");
    toggle.setAttribute("aria-pressed", String(!showing));
    input.focus({preventScroll:true});
  });
  // Opens the console, or the previewed port this address asks for.
  async function enter() {
    if (!previewPort) { location.replace(destination + "?app=1&proxyport=0"); return; }
    const last = Number(sessionStorage.getItem("webterm-preview-opened"));
    if (Date.now() - last < 5000) throw new Error("Allow cookies for this site to open a port preview.");
    const response = await window.WebTermAuth.request("/api/v1/preview?proxyport=0", {method:"POST"});
    if (!response.ok) throw new Error("The port preview could not be opened. Sign in again.");
    sessionStorage.setItem("webterm-preview-opened", String(Date.now()));
    location.reload();
  }
  async function signIn(value) {
    if (pending) return;
    error.textContent = "";
    if (!value) { error.textContent = "Enter your password."; input.focus(); return; }
    pending = true; button.disabled = true; spinner.hidden = false;
    button.setAttribute("aria-busy", "true"); label.textContent = "Signing in…";
    status.textContent = "Connecting to your workspace…";
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 12000);
    input.value = "";
    let signedIn = false;
    try {
      await window.WebTermAuth.login(value);
      value = "";
      // Password accepted: never show the form again while the terminal loads.
      for (const node of form.querySelectorAll("label, .password-row, #login-submit, #login-error")) node.style.display = "none";
      status.textContent = previewPort ? `Signed in. Opening port ${previewPort}…` : "Signed in. Opening your terminals…";
      await enter();
      signedIn = true;
    } catch (failure) {
      for (const node of form.querySelectorAll("label, .password-row, #login-submit, #login-error")) node.style.display = "";
      error.textContent = failure.name === "AbortError" ? "The workspace took too long to respond. Try again when it is ready." : failure.message;
      status.textContent = "Your terminal sessions have not been changed.";
      input.focus({preventScroll:true});
    } finally {
      value = ""; clearTimeout(timeout);
      if (signedIn) return;
      pending = false; button.disabled = false;
      button.removeAttribute("aria-busy"); spinner.hidden = true; label.textContent = "Sign in";
    }
  }
  form.addEventListener("submit", event => {event.preventDefault(); signIn(input.value);});
  performance.mark("webterm-login-ready");
  const query = new URL(location.href);
  if (query.searchParams.has("passwd")) {
    query.searchParams.delete("passwd");
    history.replaceState(null, "", query.pathname + query.search + query.hash);
    error.textContent = "Enter the password here; credentials are no longer accepted in page URLs.";
  } else if (window.WebTermAuth.saved()) {
    enter().catch(failure => { error.textContent = failure.message; });
  }
})();
