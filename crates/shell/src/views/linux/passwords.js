// Saved passwords (see passwords.rs). Runs in the page's top frame only, in a script world
// of its own: the page's scripts can't see these functions or post to this handler.
(() => {
  if (window.__blPasswords) return;
  window.__blPasswords = true;

  // Each message says which site it comes from: by the time the browser reads it, the
  // tab may have moved on (logins often redirect).
  const post = (m) => {
    m.o = location.href;
    try { window.webkit.messageHandlers.blPasswords.postMessage(JSON.stringify(m)); } catch (e) {}
  };
  const shown = (el) => !!(el.offsetWidth || el.offsetHeight || el.getClientRects().length);
  const textual = (el) => el.tagName === 'INPUT' && ['text', 'email', 'tel'].includes(el.type);
  const passwords = (scope) => Array.from(scope.querySelectorAll('input[type=password]'));
  const isNew = (el) => (el.getAttribute('autocomplete') || '').includes('new-password');

  // The username field for a password field: one marked as such in its form, or else the
  // last visible text field before it.
  const usernameFor = (pw) => {
    const scope = pw.form || document;
    const marked = scope.querySelector('input[autocomplete~="username"]');
    if (marked && shown(marked)) return marked;
    const inputs = Array.from(scope.querySelectorAll('input'));
    const before = inputs.slice(0, inputs.indexOf(pw)).filter((i) => textual(i) && shown(i));
    return before[before.length - 1] || null;
  };

  // Sites that ask for the username and the password on separate steps.
  let lastUser = '';
  document.addEventListener('change', (e) => {
    const el = e.target;
    if (textual(el) && el.value.trim() && (el.type === 'email' || /user|login|email|name/i.test(el.name + el.id + (el.getAttribute('autocomplete') || '')))) {
      lastUser = el.value.trim();
      // Kept by the browser too, for sites that ask for the password on the next page.
      post({ t: 'user', u: lastUser });
    }
  }, true);

  let last = '', lastAt = 0;
  const capture = (scope) => {
    const filled = passwords(scope).filter((p) => p.value);
    if (!filled.length) return;
    // A new password (sign-up or change forms) wins over the current one.
    let pw = filled.find(isNew);
    if (!pw && filled.length >= 2 && filled[filled.length - 1].value === filled[filled.length - 2].value) {
      pw = filled[filled.length - 1];
    }
    pw = pw || filled[0];
    const user = usernameFor(filled[0]);
    const u = (user && user.value.trim()) || lastUser;
    const key = u + '\n' + pw.value;
    if (key === last && Date.now() - lastAt < 3000) return;
    last = key; lastAt = Date.now();
    post({ t: 'submit', u, p: pw.value });
  };
  document.addEventListener('submit', (e) => capture(e.target), true);
  document.addEventListener('click', (e) => {
    const b = e.target.closest && e.target.closest('button, input[type=submit], input[type=button], [role=button]');
    if (!b) return;
    const scope = b.form || b.closest('form') || document;
    if (passwords(scope).some((p) => p.value)) capture(scope);
  }, true);
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && e.target.type === 'password' && e.target.value) capture(e.target.form || document);
  }, true);

  // ----- filling -----
  const setValue = (el, value) => {
    // The prototype's setter, so frameworks that watch the field see the change.
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(el, value);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  };
  let accounts = null;
  const handled = new WeakSet();
  const fill = (pw) => {
    if (handled.has(pw)) return;
    handled.add(pw);
    const user = usernameFor(pw);
    const pick = () => {
      const typed = user && user.value.trim();
      return typed ? accounts.find((a) => a.u === typed) : accounts[0];
    };
    const account = pick();
    if (account && !pw.value) {
      if (user && !user.value && account.u) setValue(user, account.u);
      setValue(pw, account.p);
    }
    // Another saved account typed in: its password.
    if (user) {
      user.addEventListener('change', () => {
        const a = pick();
        if (a && (!pw.value || accounts.some((x) => x.p === pw.value))) setValue(pw, a.p);
      });
    }
  };
  // Called by the browser with the accounts saved for this site, latest first.
  window.__blFill = (list) => {
    accounts = list;
    scan();
  };

  let asked = false;
  const scan = () => {
    const fields = passwords(document).filter((p) => shown(p) && !isNew(p));
    if (!fields.length) return;
    if (accounts) fields.forEach(fill);
    else if (!asked) { asked = true; post({ t: 'want' }); }
  };
  scan();
  let pending = false;
  new MutationObserver(() => {
    if (pending) return;
    pending = true;
    setTimeout(() => { pending = false; scan(); }, 300);
  }).observe(document.documentElement, { childList: true, subtree: true });
})();
