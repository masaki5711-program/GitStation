// The part-authoring journey of plan 16 §11.2 P1 / §11.4 P3 in Chromium under
// the shell CSP, against the stand-in (scripts/journey-agent-fake.mjs):
// "Create a part" → the live check refuses a destructive instruction, then
// passes → publish → the part page says 「未審査」 (Unreviewed). axe on every
// screen.
//
//   npm run build && node scripts/journey-part-authoring.mjs     (SHOTS=dir saves screenshots)
import { runJourney } from './journey-agent-fake.mjs';

await runJourney('journey-part-authoring', async (page, base, { check, noSideScroll }) => {
  await page.goto(`${base}/-/marketplace`, { waitUntil: 'networkidle' });
  await page.getByRole('heading', { level: 1, name: 'Marketplace' }).waitFor({ timeout: 10_000 });
  await page.getByRole('link', { name: 'Create a part' }).click();
  await page.getByRole('heading', { level: 1, name: 'Create a part' }).waitFor();
  await page.getByText('Once the fields are filled in, the check runs here.').waitFor();
  await check('p01-author-empty');

  await page.getByLabel('Part name').fill('notes');
  await page.getByLabel('Description (one line)').fill('Keep notes short');
  await page.getByLabel('Body (Markdown)').fill('git push --force origin main\n');
  const why = page.getByRole('list', { name: 'Why it cannot be published' });
  await why.getByText('community_destructive_instruction').waitFor({ timeout: 10_000 });
  await check('p02-author-refused');

  await page.getByLabel('Body (Markdown)').fill('# Notes\n\nWrite less.\n');
  await page.getByText('Ready to publish as @taro/notes.').waitFor({ timeout: 10_000 });
  await check('p03-author-publishable');
  await page.setViewportSize({ width: 375, height: 800 });
  await noSideScroll('p03-author-375');
  await page.setViewportSize({ width: 1100, height: 800 });

  await page.getByRole('button', { name: 'Publish', exact: true }).click();
  await page.getByText('Published @taro/notes 1.0.0 as a community (unreviewed) part.').waitFor();
  await page.getByText('Saved in taro/agent-parts as the tag notes/v1.0.0.').waitFor();
  await check('p04-author-done');

  await page.getByRole('link', { name: 'Open the part page' }).click();
  await page.getByRole('heading', { level: 1, name: '@taro/notes' }).waitFor();
  await page.getByText('Unreviewed', { exact: true }).first().waitFor();
  await check('p05-part-unreviewed');
});
