// Live browser regression against an isolated WebTerm service and X11 display.
// Example: WEBTERM_TEST_URL=http://127.0.0.1:18882 WEBTERM_PASSWORD=... \
//          WEBTERM_TEST_DISPLAY=:92 node tests/computer_replay_browser.cjs
// Requires Playwright, Chromium, and a test-only X display already running.
const assert = require('node:assert/strict');
const { chromium } = require('playwright');

(async () => {
  const base = process.env.WEBTERM_TEST_URL || 'http://127.0.0.1:18882';
  const password = process.env.WEBTERM_PASSWORD;
  const display = process.env.WEBTERM_TEST_DISPLAY;
  if (!password || !display || display.split('.')[0] === ':0')
    throw new Error('Set WEBTERM_PASSWORD and WEBTERM_TEST_DISPLAY to a dedicated X display');
  const task = `Browser replay regression ${Date.now()}`;
  async function capture() {
    const url = new URL('/mcp', base);
    url.searchParams.set('passwd', password);
    const response = await fetch(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        jsonrpc: '2.0',
        id: 1,
        method: 'tools/call',
        params: {
          name: 'computer_use',
          arguments: { display, action: 'screenshot', task, summary: '90/100 Browser regression' },
        },
      }),
    });
    const result = (await response.json()).result;
    if (result.isError) throw new Error(result.content?.[0]?.text || 'Screenshot failed');
  }
  await capture();
  await new Promise(resolve => setTimeout(resolve, 900));
  await capture();
  const browser = await chromium.launch({
    executablePath: process.env.CHROMIUM || '/usr/bin/chromium',
    headless: true,
    args: ['--no-sandbox'],
  });
  try {
    const page = await browser.newPage();
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    page.on('console', message => {
      if (/content security policy/i.test(message.text())) errors.push(message.text());
    });
    await page.goto(base);
    await page.evaluate(password => localStorage.setItem('webterm.password', password), password);
    await page.goto(new URL('/log', base).href);
    await page.locator('#tool-log-tab').waitFor();
    const row = page.locator('.tool-log-row').first();
    await row.waitFor();
    await row.click();
    const detail = row.locator('..').locator('.tool-log-details');
    await detail.waitFor({ state: 'visible' });
    await detail.locator('pre').first().waitFor();
    await row.click();
    assert.equal(await detail.isVisible(), false);
    await row.click();
    await detail.waitFor({ state: 'visible' });
    await page.locator('#computer-replay-tab').click();
    const select = page.locator('#computer-replay-task');
    await page.waitForFunction(task => [...document.querySelectorAll('#computer-replay-task option')].some(o => o.textContent.includes(task)), task);
    const value = await select.locator('option').filter({ hasText: task }).getAttribute('value');
    await select.selectOption(value);
    const image = page.locator('.computer-replay-frame');
    await image.waitFor({ state: 'visible' });
    assert.ok(await image.evaluate(img => img.complete && img.naturalWidth > 0 && img.src.startsWith('blob:')));
    assert.match(await image.getAttribute('alt'), /1 of 2/);
    await page.getByRole('button', { name: 'Next screenshot' }).click();
    await page.waitForFunction(() => document.querySelector('.computer-replay-frame')?.alt.includes('2 of 2'));
    await page.getByRole('button', { name: 'Previous screenshot' }).click();
    await page.waitForFunction(() => document.querySelector('.computer-replay-frame')?.alt.includes('1 of 2'));
    const slider = page.locator('#computer-replay-progress');
    await slider.evaluate(e => {
      e.value = e.max;
      e.dispatchEvent(new Event('change', { bubbles: true }));
    });
    await page.waitForFunction(() => document.querySelector('.computer-replay-frame')?.alt.includes('2 of 2'));
    await page.getByRole('button', { name: 'Play', exact: true }).click();
    await page.waitForFunction(() => document.querySelector('.computer-replay-frame')?.alt.includes('1 of 2'));
    await page.waitForFunction(() => document.querySelector('.computer-replay-frame')?.alt.includes('2 of 2'), null, { timeout: 10000 });
    await page.locator('#tool-log-tab').click();
    assert.equal(await detail.isVisible(), true);
    await row.click();
    assert.equal(await detail.isVisible(), false);
    assert.deepEqual(errors, []);
    console.log('PASS live authentication, CSP, JPEG replay, navigation, playback and log detail');
  } finally {
    await browser.close();
  }
})().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
