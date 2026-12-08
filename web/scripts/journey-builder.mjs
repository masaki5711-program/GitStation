// The builder journey of plan 16 §11.4 P3 in Chromium under the shell CSP,
// against the stand-in (scripts/journey-agent-fake.mjs): the catalog's
// 「公式 / 未審査」 marks → the builder (a base, a slot swapped to an
// unreviewed part, an optional slot emptied, a part added) → check → save as
// My Model → download the ZIP → apply to a project (the bot's MR) → My models
// (versions, archive after the confirm). axe on every screen, and no sideways
// scroll at 375 px.
//
//   npm run build && node scripts/journey-builder.mjs     (SHOTS=dir saves screenshots)
import { runJourney } from './journey-agent-fake.mjs';

await runJourney('journey-builder', async (page, base, { check, problems, noSideScroll }) => {
  const h1 = (name) => page.getByRole('heading', { level: 1, name }).waitFor({ timeout: 10_000 });
  /** At a narrow width the primary actions stay on screen: scrolled to, fully inside the viewport's width. */
  const reachable = async (step, locators) => {
    const width = page.viewportSize()?.width ?? 0;
    for (const [label, loc] of locators) {
      await loc.scrollIntoViewIfNeeded();
      const box = await loc.boundingBox();
      if (box === null || box.x < 0 || box.x + box.width > width + 0.5 || box.width < 24 || box.height < 24) {
        problems.push(`${step}: ${label} is not reachable at ${width}px (${JSON.stringify(box)})`);
      }
    }
  };

  // 1. The catalog says the tier in words.
  await page.goto(`${base}/-/marketplace`, { waitUntil: 'networkidle' });
  await h1('Marketplace');
  const card = (slug) => page.getByRole('listitem').filter({ has: page.getByRole('link', { name: slug, exact: true }) });
  await card('@taro/strict-reviewer').getByText('Unreviewed', { exact: true }).waitFor();
  await card('review-skill').getByText('Official', { exact: true }).waitFor();
  await check('b01-catalog-tiers');

  // 2. The builder: base, swap, empty, add.
  await page.getByRole('link', { name: 'Build an agent' }).first().click();
  await h1('Build an agent');
  await page.getByText('Choose a base in "1. Choose a base" first.').first().waitFor();
  await check('b02-builder-empty');
  await page.getByRole('radio', { name: /std-base/ }).check();
  await page.getByLabel('Slot reviewer · Agents').selectOption('@taro/strict-reviewer');
  await page.getByLabel('Slot notes · Rules').selectOption({ label: 'Leave empty' });
  await page.getByLabel('Part to add').selectOption('fmt-hook');
  await page.getByRole('button', { name: 'Add', exact: true }).click();
  await page.getByRole('list', { name: 'Added parts' }).getByText('fmt-hook').waitFor();
  await check('b03-builder-composed');

  // 3. Check: the build with its warnings, the focus on its heading.
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  const result = page.getByRole('heading', { name: 'The build' });
  await result.waitFor();
  if (!(await result.evaluate((el) => el === document.activeElement))) problems.push('the build heading does not have the focus');
  await page.getByText(/Unreviewed parts are included \(@taro\/strict-reviewer\)/).waitFor();
  await page.getByText('fmt-hook widens the permission settings', { exact: false }).waitFor();
  await page.getByText('Save this build to My models first to apply it to a project.').waitFor();
  await check('b04-build');

  // 4. Save as My Model.
  await page.getByLabel('Model name').fill('Journey model');
  await page.getByRole('button', { name: 'Save as a new model' }).click();
  await page.getByText('Saved version 1 of "Journey model".').waitFor();

  // 5. The ZIP.
  const [download] = await Promise.all([
    page.waitForEvent('download', { timeout: 10_000 }),
    page.getByRole('button', { name: 'Download the ZIP' }).click(),
  ]);
  if (download.suggestedFilename() !== 'agent-config-abababababab.zip') {
    problems.push(`ZIP name: ${download.suggestedFilename()}`);
  }
  await page.getByText('Downloaded agent-config-abababababab.zip.').waitFor();

  // 6. Apply the saved version to a project.
  await page.getByLabel('Project path').fill('acme/forge-web');
  await page.getByRole('button', { name: 'Open the merge request' }).click();
  await page.getByText('Opened merge request !12 in acme/forge-web', { exact: false }).waitFor();
  await page.getByRole('link', { name: 'Open merge request !12' }).waitFor();
  await check('b05-saved-applied');
  await page.setViewportSize({ width: 375, height: 800 });
  await noSideScroll('b05-builder-375');
  await reachable('b05-builder-375', [
    ['Check', page.getByRole('button', { name: 'Check', exact: true })],
    ['Save as version 2', page.getByRole('button', { name: 'Save as version 2 of "Journey model"' })],
    ['Save as a new model', page.getByRole('button', { name: 'Save as a new model' })],
    ['Download the ZIP', page.getByRole('button', { name: 'Download the ZIP' })],
    ['Open the merge request', page.getByRole('button', { name: 'Open the merge request' })],
  ]);
  if (process.env.SHOTS) await page.screenshot({ path: `${process.env.SHOTS}/b05-builder-375.png`, fullPage: true });
  await page.setViewportSize({ width: 1100, height: 800 });

  // 7. My models: versions, archive after the confirm.
  await page.getByRole('link', { name: 'My models' }).first().click();
  await h1('My models');
  await page.getByRole('heading', { name: 'Journey model' }).waitFor();
  await page.getByRole('button', { name: 'Show the versions' }).click();
  await page.getByRole('table', { name: 'Versions of "Journey model"' }).waitFor();
  await check('b06-models');
  await page.getByRole('button', { name: 'Archive "Journey model"' }).click();
  const dialog = page.getByRole('dialog');
  await dialog.getByRole('heading', { name: 'Archive "Journey model"?' }).waitFor();
  await check('b07-archive-confirm');
  await dialog.getByRole('button', { name: 'Archive', exact: true }).click();
  await page.getByText('Archived "Journey model".').waitFor();
  await page.getByRole('heading', { name: 'Archived (1)' }).waitFor();
  await check('b08-archived');
  await page.setViewportSize({ width: 375, height: 800 });
  await noSideScroll('b08-models-375');
  await reachable('b08-models-375', [
    ['Build an agent', page.getByRole('link', { name: 'Build an agent' }).first()],
    ['Open in the builder', page.getByRole('link', { name: 'Open in the builder: Journey model' })],
    ['Show the versions', page.getByRole('button', { name: /Show the versions|Hide the versions/ })],
  ]);
  if (process.env.SHOTS) await page.screenshot({ path: `${process.env.SHOTS}/b08-models-375.png`, fullPage: true });

  // 8. The archived model opens in the builder read-only for new versions.
  await page.setViewportSize({ width: 1100, height: 800 });
  await page.getByRole('link', { name: 'Open in the builder: Journey model' }).click();
  await page.getByText(/The model is archived, so it takes no new version/).waitFor();
  await check('b09-archived-in-builder');
});
