// Home Assistant supplies the current user's authenticated transport to custom
// panels. All private reads and writes still go through the two admin bridges.
const panelName = 'property-mail-review';
const routePattern = /^\/([a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12})\/([a-zA-Z0-9_-]{1,200})(?:\/([1-9][0-9]{0,18})\/([a-f0-9]{64}))?\/?$/;
const dollars = new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD' });
const calendarDate = new Intl.DateTimeFormat('en-US', { dateStyle: 'medium', timeZone: 'UTC' });
const dateLabel = value => calendarDate.format(new Date(`${value}T12:00:00Z`));
const deadline = new Intl.DateTimeFormat('en-US', { dateStyle: 'medium', timeStyle: 'short', timeZone: 'America/Los_Angeles' });

function el(tag, text, className) {
  const node = document.createElement(tag);
  if (text !== undefined) node.textContent = text;
  if (className) node.className = className;
  return node;
}

function button(label, action, secondary = false) {
  const control = el('button', label, secondary ? 'secondary' : '');
  control.type = 'button';
  control.addEventListener('click', action);
  return control;
}

function field(label, name, type, value = '', source = '') {
  const wrapper = el('label');
  const title = el('span', label); title.id = name + '-title';
  const input = el('input'); input.setAttribute('aria-labelledby', title.id);
  Object.assign(input, { type, name, value, required: true });
  if (type === 'text') {
    input.inputMode = 'decimal';
    input.pattern = '[0-9]+[.][0-9]{2}';
    input.placeholder = '0.00';
  }
  if (type === 'datetime-local') input.step = '1';
  wrapper.append(title, input);
  if (source) {
    const note = el('small', source); note.id = name + '-source';
    input.setAttribute('aria-describedby', note.id); wrapper.append(note);
  }
  return wrapper;
}

function dateField(label, name, type, hint) {
  const caption = { recorded: 'From the matching bill in Property', scan: 'From this scan', unclear: 'Check the original. The printed value is unclear.' }[hint.source];
  return field(label, name, type, hint.value ?? '', caption);
}

class PropertyMailReview extends HTMLElement {
  #hass; #path; #loaded; #controller;
  #source = el('section'); #body = el('section'); #status = el('p');
  #main = el('main');
  #title = el('h1', 'Review tax notice');
  #retry = button('Retry', () => this.retry(), true);

  constructor() {
    super();
    const root = this.attachShadow({ mode: 'open' });
    const css = el('link');
    css.rel = 'stylesheet';
    css.href = new URL('./mail-review.css', import.meta.url).href;
    this.#status.setAttribute('role', 'status');
    this.#status.setAttribute('aria-live', 'polite');
    this.#retry.hidden = true;
    this.#main.append(this.#title, this.#source, this.#body, this.#status, this.#retry);
    root.append(css, this.#main);
  }
  set hass(value) { this.#hass = value; this.#start(); }
  set route(value) { this.#path = value?.path; this.#start(); }
  connectedCallback() {
    const embedded = this.hasAttribute('in-property');
    this.#title.hidden = embedded;
    if (embedded) this.#main.setAttribute('role', 'presentation');
    else this.#main.removeAttribute('role');
    this.#start();
  }
  disconnectedCallback() { this.#reset(); }

  retry() {
    if (this.#retry.hidden) return;
    const focusSource = this.shadowRoot.activeElement === this.#retry;
    this.#loaded = undefined;
    this.#start(focusSource);
  }

  #reset() {
    this.#controller?.abort(); this.#controller = undefined;
    this.#loaded = undefined; this.removeAttribute('show-source');
    this.removeAttribute('source-only');
    this.#retry.hidden = true;
    this.#source.replaceChildren(); this.#body.replaceChildren(); this.#status.textContent = '';
  }

  #start(focusSource = false) {
    if (!this.isConnected || !this.#hass || this.#path === undefined || this.#path === this.#loaded) return;
    this.#reset(); this.#loaded = this.#path;
    const match = routePattern.exec(this.#path);
    if (!match) { this.#status.textContent = 'Choose a completed scan in Mail to review it here.'; return; }
    this.#controller = new AbortController();
    const [, instance_id, item_id, revision, expected_ocr_sha256] = match;
    const signal = this.#controller.signal;
    this.toggleAttribute('source-only', Boolean(revision));
    this.#title.textContent = revision ? 'Original Mail scan' : 'Review tax notice';
    this.#status.textContent = 'Opening the selected Mail scan…';
    this.#open({ instance_id, item_id, revision, expected_ocr_sha256 }, signal).then(() => {
      if (focusSource && !signal.aborted) this.#source.querySelector('button')?.focus();
    }).catch(error => {
      if (signal.aborted) return;
      this.#error(error, signal);
      this.#retry.hidden = false;
      if (focusSource) this.#retry.focus();
    });
  }

  async #open(reference, signal) {
    if (!this.hasAttribute('in-property') && location.pathname.startsWith('/property-mail-review/')) {
      const kit = await import('./kit.js').catch(() => null);
      signal.throwIfAborted();
      const host = kit?.homeAssistantReviewHost?.();
      const url = host?.panelUrl('property', `/mail-review${this.#path.replace(/\/$/, '')}`);
      if (url && host.navigate(url, { replace: true })) return;
    }
    await this.#load(reference, signal);
  }

  #error(error, signal) {
    if (!signal.aborted) this.#status.textContent = error.message;
  }
  async #request(path, signal, { body, headers, raw } = {}) {
    const response = await this.#hass.fetchWithAuth(`/api/${path}`, {
      method: body ? 'POST' : 'GET', signal, cache: 'no-store', redirect: 'error',
      body: body ? JSON.stringify(body) : undefined,
      headers: { ...(body ? { 'Content-Type': 'application/json' } : {}), ...headers },
    });
    signal.throwIfAborted();
    if (!response.ok) {
      const messages = { 400: 'Check the printed dates, cutoff times and amounts.', 403: 'An active Home Assistant administrator is required.', 404: 'The selected Mail scan or its integration is unavailable.', 409: 'The scan or ledger changed. Reopen this notice to review the latest evidence.', 413: 'This scan exceeds the review size limit.' };
      throw new Error(messages[response.status] || 'The app could not confirm the request. Reopen the notice to check its current state.');
    }
    const data = raw ? await response.blob() : await response.json();
    signal.throwIfAborted(); return data;
  }
  async #load(reference, signal) {
    const base = `ha_mail/v1/instances/${reference.instance_id}/items/${reference.item_id}`;
    const item = await this.#request(base, signal);
    if (item.id !== reference.item_id || item.scan_status !== 'completed' || !item.has_pdf) throw new Error('Mail has no completed PDF for this item.');
    if (reference.revision && String(item.revision) !== reference.revision) throw new Error('Mail has a newer version of this item. The original reviewed version cannot be verified.');
    const scan = { instance_id: reference.instance_id, item_id: reference.item_id, revision: item.revision, expected_ocr_sha256: reference.expected_ocr_sha256 ?? null };
    // A pinned evidence link must still match before exposing the current PDF.
    if (reference.expected_ocr_sha256 && !item.has_ocr) throw new Error('The reviewed scan text is no longer available in Mail.');
    const review = item.has_ocr ? await this.#review(scan, null, signal) : undefined;
    if (review?.state === 'source_changed') throw new Error('Mail’s scan text changed since this notice was reviewed. The recorded source cannot be verified.');
    const documents = `${base}/revisions/${item.revision}`;
    const source = el('div', undefined, 'source');
    source.append(el('strong', 'Original Mail scan'), el('span', item.sender || 'Sender unavailable'));
    const pdf = button('View original PDF', async () => {
      pdf.disabled = true;
      try {
        const { createPdfDocument } = await import('./kit.js');
        const document = createPdfDocument(signal, owner => this.#request(`${documents}/pdf`, owner, { raw: true }));
        const url = await document.url();
        signal.throwIfAborted();
        const link = el('a', 'Open PDF in a new tab ↗');
        link.href = url; link.target = '_blank'; link.rel = 'noopener noreferrer';
        const viewer = document.frame(this.ownerDocument, 'Original scanned bill');
        if (viewer) { this.#source.append(viewer); this.setAttribute('show-source', ''); }
        pdf.replaceWith(link); link.focus();
      } catch (error) { this.#error(error, signal); pdf.disabled = false; }
    }, true);
    source.append(pdf); this.#source.replaceChildren(source);
    if (!review) { this.#status.textContent = 'Text recognition is unavailable. The original PDF is available above.'; return; }
    this.#status.textContent = '';
    if (!reference.revision && (review.state === 'unrecognized' || review.state === 'parcel_mismatch')) {
      this.#status.textContent = review.state === 'parcel_mismatch' ? 'This notice belongs to a different parcel. It stays in Mail.' : 'This scan does not identify one Los Angeles County supplemental bill. It stays in Mail.';
      return;
    }
    scan.expected_ocr_sha256 = review.ocr_sha256;
    const details = el('details'); details.append(el('summary', 'Read scanned text'));
    details.addEventListener('toggle', async () => {
      if (!details.open || details.querySelector('pre')) return;
      const text = el('pre', 'Loading scanned text…'); details.append(text);
      try { const ocr = await this.#request(`${documents}/ocr`, signal); text.textContent = ocr.pages.join('\n\n'); }
      catch (error) { text.remove(); this.#error(error, signal); }
    });
    this.#source.append(details);
    const verifySource = async () => {
      const latest = await this.#request(base, signal);
      if (latest.id !== item.id || latest.revision !== item.revision || !latest.has_pdf || latest.scan_status !== 'completed') {
        throw new Error('Mail updated this scan. Reopen it to check the current document.');
      }
    };
    if (!reference.revision) this.#form(scan, review, verifySource, signal);
  }
  #review(scan, confirmed, signal) {
    return this.#request('property/v1/imports/mail-notice-review', signal, { body: { scan, confirmed } });
  }
  #form(scan, review, verifySource, signal) {
    const heading = el('h2', 'Printed bill details');
    const identity = el('p', `Parcel ${review.parcel} · ${review.fiscal_year}–${review.fiscal_year + 1} · Sequence ${review.sequence}`, 'meta');
    const form = el('form'); form.append(heading, identity, el('p', 'Check each value against the original bill. Enter cutoff times in Los Angeles time.'), dateField('Notice date', 'notice_date', 'date', review.dates.notice));
    for (const [i, amount] of review.amounts.entries()) {
      const group = el('fieldset'); const n = i + 1;
      group.append(el('legend', `Installment ${n}`), field('Amount ($)', `amount${n}`, 'text', amount === null ? '' : (amount / 100).toFixed(2), amount === null ? '' : 'From this scan'), dateField('Due date', `due${n}`, 'date', review.dates.due[i]), dateField('Delinquent after', `cutoff${n}`, 'datetime-local', review.dates.cutoff[i]));
      form.append(group);
    }
    const next = el('button', 'Preview notice'); next.type = 'submit'; form.append(next);
    form.addEventListener('submit', async event => {
      event.preventDefault(); if (next.disabled) return;
      const inputs = new FormData(form);
      const cutoff = n => { const value = inputs.get(`cutoff${n}`); return value.length === 16 ? value + ':00' : value; };
      const confirmed = { notice_date: inputs.get('notice_date'), installments: [1, 2].map(n => ({ amount: inputs.get(`amount${n}`), due_date: inputs.get(`due${n}`), delinquent_at: cutoff(n) })) };
      next.disabled = true; form.inert = true; this.#status.textContent = 'Checking the ledger…';
      try {
        await verifySource();
        const result = await this.#review(scan, confirmed, signal);
        if (result.state === 'source_changed') throw new Error('Mail updated this scan. Reopen the notice to review the new text.');
        if (result.state === 'conflict') throw new Error('The printed terms conflict with an existing bill. The ledger is unchanged. Check the source before proceeding.');
        if (result.state !== 'ready' && result.state !== 'already_recorded') throw new Error('This scan no longer matches the confirmed property. Reopen the notice.');
        const verifyReviewedSource = async () => {
          const current = await this.#review(scan, null, signal);
          if (current.state !== 'needs_review' || current.ocr_sha256 !== scan.expected_ocr_sha256) {
            throw new Error('Mail updated this scan. Reopen the notice to review the current evidence.');
          }
        };
        this.#showResult(result, form, confirmed.notice_date, verifyReviewedSource, signal);
      } catch (error) { this.#error(error, signal); }
      finally { form.inert = false; next.disabled = false; }
    });
    this.#body.replaceChildren(form);
  }
  #showResult(result, form, noticeDate, verifySource, signal) {
    const duplicate = result.state === 'already_recorded';
    const notice = duplicate ? result.notice : result.preview.input.observations[0].observation.data;
    const heading = el('h2', duplicate ? 'Already in Property' : 'Confirm supplemental bill'); heading.tabIndex = -1;
    const parts = [heading, el('p', `Parcel ${notice.identity.parcel} · ${notice.identity.fiscal_year}–${notice.identity.fiscal_year + 1} · Sequence ${notice.identity.sequence}`, 'meta')];
    parts.push(el('p', `${duplicate ? "Recorded evidence date" : "Notice dated"} ${dateLabel(duplicate ? result.notice_date : noticeDate)}`));
    for (const item of notice.installments) {
      const row = el('article'); row.append(el('h3', `Installment ${item.number}`), el('strong', dollars.format(item.amount_cents / 100)), el('p', `Due ${dateLabel(item.due_date)}`), el('p', `Delinquent after ${deadline.format(new Date(item.delinquent_at))} (Los Angeles)`)); parts.push(row);
    }
    const actions = el('div', undefined, 'review-actions');
    const back = button('Edit printed details', () => { this.#body.replaceChildren(form); this.#status.textContent = ''; form.querySelector('input').focus(); }, true);
    if (duplicate) this.#status.textContent = 'The amounts and deadlines match the existing bill. No new obligation was created.';
    else {
      this.#status.textContent = '';
      const showSource = button('Check original scan', () => {
        const control = this.#source.querySelector('.source button, .source a');
        if (control) { control.scrollIntoView({ block: 'center' }); control.focus(); if (control.matches('button')) control.click(); }
      }, true);
      actions.append(showSource);
      const { preview } = result;
      const bytes = crypto.getRandomValues(new Uint8Array(16));
      const idempotency_key = Array.from(bytes, byte => byte.toString(16).padStart(2,'0')).join('');
      const apply = button('Add reviewed bill', async () => {
        apply.disabled = true; back.disabled = true;
        try {
          await verifySource();
          const receipt = await this.#request('property/v1/imports', signal, { headers: { 'If-Match': `"${preview.revision}"` }, body: { preview, if_match: preview.revision, idempotency_key } });
          this.#status.textContent = receipt.added === 1 ? 'Bill added to Property.' : 'This bill is already recorded.';
          this.dispatchEvent(new Event('property-mail-review-recorded', { bubbles: true }));
          apply.remove(); back.remove(); heading.textContent = 'Recorded in Property'; heading.focus();
        } catch (error) { this.#error(error, signal); apply.disabled = false; back.disabled = false; }
      }); actions.prepend(apply);
    }
    actions.append(back); this.#body.replaceChildren(...parts, actions); heading.focus();
  }
}
customElements.define(panelName, PropertyMailReview);
