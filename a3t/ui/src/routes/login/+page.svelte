<script lang="ts">
  import { goto } from '$app/navigation';
  import { login, setFirstPassword, isAuthenticated, ssoStartUrl, socialStartUrl, completeSso, type Social } from '$lib/stores/auth';
  import { API_BASE } from '$lib/config';
  import { onMount } from 'svelte';

  let email = $state('');
  let password = $state('');
  /// ID-9: an account with an authenticator (SuperAdmin, SecurityAdmin) gives
  /// its code as a second step, once FlowR has found the password right.
  let otp = $state('');
  let codeStep = $state(false);
  let otpInput = $state<HTMLInputElement | null>(null);
  /// The password was right; the account must set up an authenticator first.
  let needSetup = $state(false);
  /// FlowR couldn't check the password on its own: the code step is offered.
  let mayHaveCode = $state(false);
  let error = $state('');
  let loading = $state(false);

  // Sign in through your organisation's own identity provider. Checked first, so
  // an unknown organisation is said here, not on a bare error page.
  let ssoOpen = $state(false);
  let orgId = $state('');
  let ssoLeaving = $state(false);
  let ssoError = $state('');
  async function ssoGo(e: Event) {
    e.preventDefault();
    const v = orgId.trim();
    if (!v) return;
    error = ''; ssoError = ''; ssoLeaving = true;
    const url = ssoStartUrl(v);
    const res = await fetch(url, { redirect: 'manual' }).catch(() => null);
    if (res && (res.type === 'opaqueredirect' || (res.status >= 300 && res.status < 400))) { window.location.href = url; return; }
    ssoLeaving = false;
    if (!res) { ssoError = 'The sign-in service can\'t be reached. Try again in a moment.'; return; }
    if (res.status === 404) {
      ssoError = v.includes('@')
        ? `No organisation signs in with single sign-on for ${v.split('@')[1]}. Use your email and password above, or ask your administrator.`
        : `No organisation called "${v}" signs in with single sign-on. Check the name, or use your work email.`;
      return;
    }
    const j = await res.json().catch(() => ({}));
    ssoError = j.error ?? 'Single sign-on is not available right now.';
  }

  // Forgot password: Keycloak emails a link to set a new one. The answer is the
  // same whether or not the account exists.
  let forgotOpen = $state(false);
  let forgotEmail = $state('');
  let forgotBusy = $state(false);
  let forgotSent = $state('');
  let forgotError = $state('');
  function openForgot() { forgotOpen = true; forgotEmail = email; forgotSent = ''; forgotError = ''; error = ''; }
  async function sendReset(e: Event) {
    e.preventDefault();
    const v = forgotEmail.trim();
    if (!v.includes('@')) { forgotError = 'Enter the email you sign in with.'; return; }
    forgotBusy = true; forgotError = '';
    const res = await fetch(`${API_BASE}/auth/forgot`, {
      method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ email: v, return: window.location.origin }),
    }).catch(() => null);
    forgotBusy = false;
    if (!res) { forgotError = 'The sign-in service can\'t be reached. Try again in a moment.'; return; }
    const j = await res.json().catch(() => ({}));
    if (!res.ok) { forgotError = j.error ?? 'Could not send the link. Try again later.'; return; }
    forgotSent = v;
  }

  onMount(() => {
    // Back from the organisation's sign-in?
    const sso = completeSso();
    if (sso && !sso.ok) error = sso.error ?? 'Sign-in failed';
    try { const e = sessionStorage.getItem('a3t_sso_error'); if (e) { error = e; sessionStorage.removeItem('a3t_sso_error'); } } catch { /* private mode */ }
    // Already logged in? Redirect to app
    const unsub = isAuthenticated.subscribe(v => { if (v) goto('/'); });
    return unsub;
  });

  async function handleSubmit(e?: Event) {
    e?.preventDefault();
    if (loading) return;
    error = ''; needSetup = false; mayHaveCode = false;
    loading = true;
    const result = await login(email, password, codeStep ? otp : undefined);
    loading = false;
    if (result.ok) {
      goto('/');
    } else if (result.code === 'password_change_required') {
      // The password was right but temporary: choose your own before going in.
      codeStep = false;
      choosing = true; newPassword = ''; confirmPassword = ''; chooseError = '';
    } else if (result.code === 'otp_required' || result.code === 'otp_invalid') {
      // The password was right: the code is the next step.
      if (result.code === 'otp_invalid') error = result.error || "That code didn't work.";
      codeStep = true; otp = '';
      setTimeout(() => otpInput?.focus(), 0);
    } else if (result.code === 'not_checked') {
      // FlowR couldn't tell a wrong password from a missing code: say so, and
      // let an account with an authenticator go on to its code.
      error = result.error || 'Sign-in failed.';
      mayHaveCode = true;
    } else if (result.code === 'otp_setup_required') {
      codeStep = false; needSetup = true;
      error = result.error || 'Set up an authenticator app to finish signing in.';
    } else {
      error = result.error || 'Sign-in failed.';
      // Back on the password step (e.g. the password changed meanwhile).
      if (codeStep) { codeStep = false; otp = ''; password = ''; }
    }
  }

  /// Six digits typed or pasted: sign in without waiting for the button.
  function onCode() {
    otp = otp.replace(/\D/g, '').slice(0, 6);
    if (otp.length === 6) handleSubmit();
  }

  function otherAccount() { codeStep = false; otp = ''; password = ''; error = ''; }

  // ── First sign-in: an admin gave a temporary password; choose your own. ──
  let choosing = $state(false);
  let newPassword = $state('');
  let confirmPassword = $state('');
  let chooseError = $state('');
  let chooseBusy = $state(false);
  async function chooseSubmit(e: Event) {
    e.preventDefault();
    chooseError = '';
    if (newPassword.length < 8) { chooseError = 'Use at least 8 characters.'; return; }
    if (newPassword !== confirmPassword) { chooseError = "The two passwords don't match."; return; }
    if (newPassword === password) { chooseError = 'Choose a password different from the temporary one.'; return; }
    chooseBusy = true;
    const r = await setFirstPassword(email, password, newPassword);
    chooseBusy = false;
    if (r.ok) { password = ''; newPassword = ''; confirmPassword = ''; goto('/'); }
    else chooseError = r.error ?? 'Could not set your password.';
  }
  function chooseCancel() { choosing = false; password = ''; newPassword = ''; confirmPassword = ''; chooseError = ''; }

  // ── Sign in with Google, GitHub or LinkedIn. The first time is also the
  // sign-up: the console then sets up the person's handle and demo project.
  // Email and password (staff, invited accounts) and organisation sign-in are
  // under "Other ways to sign in". ──
  let leaving = $state<Social | null>(null);
  let others = $state(false);
  function social(p: Social) { error = ''; leaving = p; window.location.href = socialStartUrl(p); }
  const SOCIAL_LABEL: Record<Social, string> = { google: 'Google', github: 'GitHub', linkedin: 'LinkedIn' };
</script>

<svelte:head>
  <title>Sign in — A3T</title>
</svelte:head>

<div class="auth-page">
  <div class="auth-card">
    <div class="auth-header">
      <span class="auth-logo">A3T</span>
      <p class="auth-tagline">the agent platform</p>
    </div>

    {#if choosing}
      <h1>Choose your password</h1>
      <p class="auth-sub">Your account has a temporary password. Choose your own to finish setting it up; you'll use it from now on.</p>
      {#if chooseError}<div class="auth-error">{chooseError}</div>{/if}
      <form onsubmit={chooseSubmit}>
        <div class="field">
          <label for="cp-email">Email</label>
          <input id="cp-email" type="email" value={email} readonly autocomplete="username" />
        </div>
        <div class="field">
          <label for="cp-new">New password</label>
          <!-- svelte-ignore a11y_autofocus -->
          <input id="cp-new" type="password" bind:value={newPassword} oninput={() => (chooseError = '')} placeholder="At least 8 characters" required autocomplete="new-password" autofocus />
        </div>
        <div class="field">
          <label for="cp-confirm">Confirm new password</label>
          <input id="cp-confirm" type="password" bind:value={confirmPassword} oninput={() => (chooseError = '')} placeholder="The same again" required autocomplete="new-password" />
        </div>
        <button type="submit" class="auth-submit" disabled={chooseBusy}>
          {#if chooseBusy}<span class="spinner"></span> Setting your password...{:else}Set password and sign in{/if}
        </button>
      </form>
      <div class="choose-back"><button type="button" class="link-btn" onclick={chooseCancel}>Back to sign in</button></div>
    {:else if forgotOpen}
      <h1>Reset your password</h1>
      <p class="auth-sub">We'll email you a link to set a new one.</p>
      {#if forgotSent}
        <div class="auth-ok">If <b>{forgotSent}</b> has an account, a link is on its way. It works for 30 minutes.</div>
        <button type="button" class="auth-submit" onclick={() => (forgotOpen = false)}>Back to sign in</button>
      {:else}
        {#if forgotError}<div class="auth-error">{forgotError}</div>{/if}
        <form onsubmit={sendReset}>
          <div class="field">
            <label for="forgot-email">Email</label>
            <!-- svelte-ignore a11y_autofocus -->
            <input id="forgot-email" type="email" bind:value={forgotEmail} placeholder="you@company.com" required autocomplete="email" autofocus />
          </div>
          <button type="submit" class="auth-submit" disabled={forgotBusy}>
            {#if forgotBusy}<span class="spinner"></span> Sending…{:else}Send reset link{/if}
          </button>
        </form>
        <p class="auth-hint">Sign in with your organisation? Reset your password there — A3T never holds it.</p>
        <button type="button" class="link-btn back" onclick={() => (forgotOpen = false)}>← Back to sign in</button>
      {/if}
    {:else}
      {#if codeStep}
        <h1>Authenticator code</h1>
        <p class="auth-sub">Enter the 6-digit code from your authenticator app for <b>{email}</b>.</p>

        {#if error}
          <div class="auth-error">{error}</div>
        {/if}

        <form onsubmit={handleSubmit}>
          <div class="field">
            <label for="otp">Code</label>
            <input id="otp" class="otp-input" bind:this={otpInput} type="text" inputmode="numeric" pattern="[0-9]*" maxlength="6" bind:value={otp} oninput={onCode} placeholder="000000" autocomplete="one-time-code" required />
          </div>
          <button type="submit" class="auth-submit" disabled={loading || otp.length !== 6}>
            {#if loading}
              <span class="spinner"></span> Checking...
            {:else}
              Verify and sign in
            {/if}
          </button>
        </form>
        <div class="code-links">
          <button type="button" class="link-btn small" onclick={otherAccount}>← Use a different account</button>
          <a class="link-btn small" href={`${API_BASE}/auth/account`} target="_blank" rel="noopener">Lost your authenticator?</a>
        </div>
      {:else}
      <h1>Sign in to A3T</h1>
      <p class="auth-sub">New here? Signing in creates your account and a demo project to learn in.</p>

      {#if error}
        <div class="auth-error">{error}{#if needSetup} <a class="link-btn small" href={`${API_BASE}/auth/account`} target="_blank" rel="noopener">Set up an authenticator</a>{/if}{#if mayHaveCode} <button type="button" class="link-btn small" onclick={() => { codeStep = true; otp = ''; error = ''; mayHaveCode = false; setTimeout(() => otpInput?.focus(), 0); }}>Enter my authenticator code</button>{/if}</div>
      {/if}

      <div class="social">
        <button type="button" class="social-btn" disabled={!!leaving} onclick={() => social('google')}>
          <svg viewBox="0 0 24 24" aria-hidden="true"><path fill="#4285F4" d="M23.5 12.3c0-.8-.1-1.6-.2-2.3H12v4.4h6.5a5.6 5.6 0 0 1-2.4 3.6v3h3.9c2.3-2.1 3.5-5.2 3.5-8.7z"/><path fill="#34A853" d="M12 24c3.2 0 6-1.1 8-2.9l-3.9-3c-1.1.7-2.5 1.2-4.1 1.2-3.1 0-5.8-2.1-6.7-5H1.3v3.1A12 12 0 0 0 12 24z"/><path fill="#FBBC05" d="M5.3 14.3a7.2 7.2 0 0 1 0-4.6V6.6h-4a12 12 0 0 0 0 10.8l4-3.1z"/><path fill="#EA4335" d="M12 4.8c1.8 0 3.3.6 4.6 1.8l3.4-3.4A12 12 0 0 0 1.3 6.6l4 3.1c.9-2.9 3.6-4.9 6.7-4.9z"/></svg>
          <span>{leaving === 'google' ? 'Opening Google…' : 'Continue with Google'}</span>
        </button>
        <button type="button" class="social-btn" disabled={!!leaving} onclick={() => social('github')}>
          <svg viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M12 .5a11.5 11.5 0 0 0-3.6 22.4c.6.1.8-.3.8-.6v-2c-3.2.7-3.9-1.5-3.9-1.5-.5-1.3-1.3-1.7-1.3-1.7-1-.7.1-.7.1-.7 1.2.1 1.8 1.2 1.8 1.2 1 1.8 2.7 1.3 3.4 1 .1-.8.4-1.3.7-1.6-2.6-.3-5.3-1.3-5.3-5.7 0-1.3.5-2.3 1.2-3.1-.1-.3-.5-1.5.1-3.1 0 0 1-.3 3.2 1.2a11 11 0 0 1 5.8 0c2.2-1.5 3.2-1.2 3.2-1.2.6 1.6.2 2.8.1 3.1.7.8 1.2 1.9 1.2 3.1 0 4.4-2.7 5.4-5.3 5.7.4.4.8 1.1.8 2.2v3.2c0 .3.2.7.8.6A11.5 11.5 0 0 0 12 .5z"/></svg>
          <span>{leaving === 'github' ? 'Opening GitHub…' : 'Continue with GitHub'}</span>
        </button>
        <button type="button" class="social-btn" disabled={!!leaving} onclick={() => social('linkedin')}>
          <svg viewBox="0 0 24 24" aria-hidden="true"><rect width="24" height="24" rx="4" fill="#0A66C2"/><path fill="#fff" d="M7.1 9.5H4.6V19h2.5V9.5zM5.9 5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3zM19.4 13.6c0-2.6-1.4-4.3-3.7-4.3-1.3 0-2.2.7-2.6 1.4V9.5h-2.4V19h2.5v-5c0-1.3.6-2.2 1.8-2.2 1.1 0 1.6.8 1.6 2.2v5h2.5v-5.4z"/></svg>
          <span>{leaving === 'linkedin' ? 'Opening LinkedIn…' : 'Continue with LinkedIn'}</span>
        </button>
      </div>
      <p class="social-note">We get only your name and email from {leaving ? SOCIAL_LABEL[leaving] : 'the provider'}. Nothing to fill in.</p>

      {#if !others}
        <button type="button" class="link-btn others" onclick={() => (others = true)}>Other ways to sign in</button>
      {:else}
      <div class="sso-or"><span>or with email</span></div>
      <form onsubmit={handleSubmit}>
        <div class="field">
          <label for="email">Email or username</label>
          <!-- Either signs in (the realm takes both); a plain username such as admin is not an email (UAT R10). -->
          <input id="email" type="text" bind:value={email} placeholder="you@company.com" required autocomplete="username" spellcheck="false" autocapitalize="off" />
        </div>
        <div class="field">
          <div class="label-row">
            <label for="password">Password</label>
            <button type="button" class="link-btn small" onclick={openForgot}>Forgot password?</button>
          </div>
          <input id="password" type="password" bind:value={password} placeholder="Password" required autocomplete="current-password" />
        </div>
        <button type="submit" class="auth-submit" disabled={loading}>
          {#if loading}
            <span class="spinner"></span> Signing in...
          {:else}
            Sign in
          {/if}
        </button>
      </form>

      <div class="sso-or"><span>or your organisation</span></div>
      {#if !ssoOpen}
        <button type="button" class="sso-submit" onclick={() => { ssoOpen = true; ssoError = ''; }}>
          <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" aria-hidden="true"><circle cx="5" cy="8" r="3"/><path d="M8 8h7M12.5 8v2.5M14.5 8v2"/></svg>
          Sign in with single sign-on
        </button>
      {:else}
        <form class="sso" onsubmit={ssoGo}>
          <div class="field">
            <label for="org">Work email or organisation</label>
            <!-- svelte-ignore a11y_autofocus -->
            <input id="org" bind:value={orgId} placeholder="you@yourcompany.com" autocomplete="email" autofocus class:bad={!!ssoError} oninput={() => (ssoError = '')} />
            {#if ssoError}<div class="field-error">{ssoError}</div>{:else}<div class="field-hint">You'll sign in on your organisation's own page.</div>{/if}
          </div>
          <div class="sso-actions">
            <button type="submit" class="sso-submit primary" disabled={ssoLeaving || !orgId.trim()}>
              {#if ssoLeaving}<span class="spinner dark"></span> Opening your organisation…{:else}Continue{/if}
            </button>
            <button type="button" class="link-btn" onclick={() => { ssoOpen = false; ssoError = ''; }}>Cancel</button>
          </div>
        </form>
      {/if}
      {/if}
      {/if}
    {/if}
  </div>

  <div class="auth-aside">
    <div class="aside-content">
      <h2>Build agents that think, remember, and act.</h2>
      <p>A3T runs your AI agents behind an API, gives each one a memory that lasts, and governs what every agent and person may do.</p>
      <div class="aside-features">
        <div class="af"><span class="af-ico">A</span> Agents — called over an API; versioned, branched and cloned like code</div>
        <div class="af"><span class="af-ico">M</span> Memory — working, episodic, semantic and procedural, kept per agent</div>
        <div class="af"><span class="af-ico">G</span> Governance — sign-in per organisation, a role per project, every decision logged</div>
      </div>
    </div>
  </div>
</div>

<style>
  .auth-page {
    display: flex;
    height: 100vh;
    background: var(--bg-page);
  }

  .auth-card {
    width: 440px;
    display: flex;
    flex-direction: column;
    justify-content: center;
    padding: 48px 52px;
    background: var(--bg-surface);
    border-right: 1px solid var(--border);
  }

  .auth-header { margin-bottom: 36px; }
  .auth-logo {
    font-family: var(--font-serif);
    font-size: 28px;
    font-weight: 600;
    letter-spacing: -0.02em;
  }
  .auth-logo::after {
    content: '';
    display: inline-block;
    width: 6px; height: 6px;
    background: var(--ephemeral);
    border-radius: 50%;
    margin-left: 6px;
    vertical-align: middle;
    margin-bottom: 3px;
  }
  .auth-tagline {
    font-family: var(--font-serif);
    font-size: 13px;
    font-style: italic;
    color: var(--text-4);
    margin-top: 2px;
  }

  h1 {
    font-family: var(--font-serif);
    font-size: 24px;
    font-weight: 500;
    letter-spacing: -0.02em;
    margin-bottom: 6px;
  }
  .auth-sub { font-size: 13px; color: var(--text-3); margin-bottom: 24px; }

  .auth-error {
    background: var(--err-bg);
    color: #952d2d;
    border: 1px solid var(--err);
    border-radius: var(--r-sm);
    padding: 8px 12px;
    font-size: 13px;
    margin-bottom: 16px;
  }

  form { display: flex; flex-direction: column; gap: 16px; }

  .field { display: flex; flex-direction: column; gap: 4px; }
  .field label {
    font-size: 12px; font-weight: 500; color: var(--text-2);
  }
  .field input {
    padding: 10px 14px;
    border: 1px solid var(--border);
    border-radius: var(--r-sm);
    font-size: 14px;
    font-family: var(--font-sans);
    background: var(--bg-surface);
    transition: border-color 0.15s;
  }
  .field input:focus {
    outline: none;
    border-color: var(--spec);
    box-shadow: 0 0 0 2px var(--spec-bg);
  }
  .field input::placeholder { color: var(--text-5); }

  .auth-submit {
    padding: 11px 20px;
    background: var(--text-1);
    color: white;
    border: none;
    border-radius: var(--r-sm);
    font-size: 14px;
    font-weight: 500;
    cursor: pointer;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    transition: background 0.15s;
    margin-top: 4px;
  }
  .auth-submit:hover { background: #000; }
  .auth-submit:disabled { opacity: 0.6; cursor: not-allowed; }

  .spinner {
    width: 14px; height: 14px;
    border: 2px solid rgba(255,255,255,0.3);
    border-top-color: white;
    border-radius: 50%;
    animation: spin 0.6s linear infinite;
  }
  .spinner.dark { border-color: var(--border); border-top-color: var(--spec); }
  @keyframes spin { to { transform: rotate(360deg); } }

  .link-btn {
    color: var(--spec);
    font-weight: 500;
    text-decoration: none;
  }
  .link-btn:hover { text-decoration: underline; }
  .link-btn {
    background: none;
    border: none;
    padding: 0;
    font-size: 13px;
    font-family: inherit;
    cursor: pointer;
  }

  /* Request Early Access modal */
  @keyframes fade { from { opacity: 0; } to { opacity: 1; } }
  @keyframes pop { from { transform: translateY(8px) scale(0.98); opacity: 0; } to { transform: none; opacity: 1; } }

  /* Right aside */
  .auth-aside {
    flex: 1;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 48px;
    background: linear-gradient(135deg, var(--bg-page) 0%, var(--bg-subtle) 100%);
  }
  .aside-content { max-width: 480px; }
  .aside-content h2 {
    font-family: var(--font-serif);
    font-size: 32px;
    font-weight: 500;
    letter-spacing: -0.02em;
    line-height: 1.3;
    margin-bottom: 14px;
  }
  .aside-content p {
    font-size: 15px;
    color: var(--text-2);
    line-height: 1.6;
    margin-bottom: 28px;
  }


  .aside-features { display: flex; flex-direction: column; gap: 12px; }
  .af {
    display: flex; align-items: center; gap: 12px;
    font-size: 13px; color: var(--text-2);
  }
  .af-ico {
    width: 28px; height: 28px;
    border-radius: 6px;
    display: grid; place-items: center;
    font-family: var(--font-mono);
    font-size: 11px; font-weight: 700;
    color: white;
    flex-shrink: 0;
  }
  .af:nth-child(1) .af-ico { background: var(--spec); }
  .af:nth-child(2) .af-ico { background: var(--runtime); }
  .af:nth-child(3) .af-ico { background: var(--control); }

  /* Tablet */
  @media (max-width: 1024px) {
    .auth-card { width: 380px; padding: 36px 40px; }
    .aside-content h2 { font-size: 26px; }
    .auth-aside { padding: 36px; }
  }

  /* Phone */
  @media (max-width: 768px) {
    .auth-page { flex-direction: column; }
    .auth-card {
      width: 100%;
      border-right: none;
      border-bottom: 1px solid var(--border);
      padding: 32px 24px;
      flex: 1;
    }
    .auth-aside { display: none; }
    .auth-header { margin-bottom: 28px; }
    h1 { font-size: 22px; }
  }

  /* Small phone */
  @media (max-width: 400px) {
    .auth-card { padding: 24px 18px; }
  }
    .label-row { display: flex; align-items: baseline; justify-content: space-between; }
  .link-btn.small { font-size: 12px; }
  .link-btn.back { margin-top: 14px; font-size: 13px; }
  .auth-ok { margin-bottom: 16px; padding: 10px 12px; border-radius: 8px; background: #ecf6f0; border: 1px solid #b9dcc6; color: #1f5b3a; font-size: 13px; line-height: 1.5; }
  .auth-hint { margin: 14px 0 0; font-size: 12px; color: var(--text-4, #8a8578); line-height: 1.5; }
  .field-hint { margin-top: 4px; font-size: 12px; color: var(--text-4, #8a8578); }
  .otp-input { font-family: var(--font-mono, ui-monospace, monospace); font-size: 22px; letter-spacing: 0.35em; text-align: center; }
  .code-links { display: flex; justify-content: space-between; gap: 12px; margin-top: 14px; flex-wrap: wrap; }
  .field-error { margin-top: 6px; font-size: 12.5px; color: #b42318; line-height: 1.45; }
  .field input.bad { border-color: #e3a29a; }
  .sso-submit { display: inline-flex; align-items: center; justify-content: center; gap: 8px; }
  .sso-submit.primary { background: var(--text-1, #1c1b19); border-color: var(--text-1, #1c1b19); color: #fff; }
  .sso-submit.primary:hover:not(:disabled) { opacity: .9; }
  .sso-actions { display: flex; align-items: center; gap: 14px; }
  .sso-actions .sso-submit { flex: 1; }
  .social { display: flex; flex-direction: column; gap: 10px; margin-top: 6px; }
  .social-btn { display: flex; align-items: center; justify-content: center; gap: 10px; width: 100%; padding: 11px 14px; border-radius: 8px; border: 1px solid var(--border, #d9d4c8); background: var(--bg-surface, #fff); color: var(--text-1, #222); font: inherit; font-size: 14px; font-weight: 600; cursor: pointer; }
  .social-btn:hover:not(:disabled) { background: var(--bg-subtle); border-color: var(--text-4); }
  .social-btn:disabled { opacity: 0.6; cursor: default; }
  .social-btn svg { width: 20px; height: 20px; flex: none; }
  .social-note { margin-top: 12px; font-size: 12px; color: var(--text-4); line-height: 1.5; text-align: center; }
  .link-btn.others { display: block; margin: 18px auto 0; font-size: 13px; }
  .sso-or { display: flex; align-items: center; gap: 10px; margin: 18px 0 6px; color: var(--text-3, #8a8578); font-size: 12px; }
  .sso-or::before, .sso-or::after { content: ''; flex: 1; height: 1px; background: var(--border, #e5e1d8); }
  .sso .field { margin-bottom: 10px; }
  .sso-submit { width: 100%; padding: 10px; border-radius: 8px; border: 1px solid var(--border, #d9d4c8); background: var(--bg-surface, #fff); color: var(--text-1, #222); font: inherit; font-weight: 600; cursor: pointer; }
  .sso-submit:hover:not(:disabled) { border-color: var(--text-2, #555); }
  .sso-submit:disabled { opacity: .55; cursor: default; }
  .choose-back { margin-top: 14px; text-align: center; }
</style>
