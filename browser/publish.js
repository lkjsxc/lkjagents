async page => {
  const task = __TASK__;
  const result = value => JSON.stringify(value);
  const refuse = error => result({ error });
  const deadline = Date.now() + task.timeout * 1000;
  const wait = (limit = 15000) => {
    const remaining = deadline - Date.now();
    if (remaining <= 0) throw new Error('provider deadline expired');
    return Math.min(limit, remaining);
  };
  const options = () => ({ timeout: wait() });
  const click = async (element, limit = 15000) => {
    await element.waitFor({ state: 'visible', timeout: wait(limit) });
    await page.waitForFunction(node => !node.matches(':disabled, [aria-disabled=true]') &&
      !node.closest('[aria-disabled=true]'), await element.elementHandle(options()),
      { timeout: wait(limit), polling: 120 });
    // A background tab may not tick the animation frames used by click actionability.
    await element.evaluate(node => {
      if (node.matches(':disabled, [aria-disabled=true]') || node.closest('[aria-disabled=true]'))
        throw new Error('provider control is disabled');
      node.click();
    }, null, { timeout: wait(limit) });
  };
  let step = 'open the provider page';

  const open = async path => {
    const response = await page.goto(new URL(path, task.origin).href, {
      waitUntil: 'domcontentloaded', ...options(),
    });
    if (response?.status() >= 400)
      return 'provider returned HTTP ' + response.status();
    if (new URL(page.url()).origin !== task.origin || /\/(?:login|i\/flow\/login)(?:\/|$)/.test(new URL(page.url()).pathname))
      return 'sign-in is required in the selected browser';
  };

  const xAccount = async () => {
    const profile = page.getByTestId('AppTabBar_Profile_Link');
    const href = await profile.getAttribute('href', options());
    const url = href && new URL(href, task.origin);
    return url?.origin === task.origin ? /^\/([a-z0-9_]{1,15})\/?$/i.exec(url.pathname)?.[1] : undefined;
  };

  const xField = () => page.getByRole('main').getByTestId('tweetTextarea_0');
  const xButton = () => page.getByRole('main').getByTestId('tweetButtonInline');
  const xComposer = () => xButton().locator('xpath=ancestor::*')
    .filter({ has: page.getByTestId('tweetTextarea_0') }).last();
  const xFileSelector = 'input[type=file][data-testid=fileInput]';

  const xReview = mode => xComposer().evaluate(async (composer, { mode, origin, account, text, image, fileSelector }) => {
    if (location.origin !== origin || location.pathname !== '/home')
      return { error: 'the X Home composer changed' };
    const profiles = document.querySelectorAll('[data-testid=AppTabBar_Profile_Link]');
    const profile = profiles.length === 1 && new URL(profiles[0].getAttribute('href') || '/', origin);
    if (!profile || profile.origin !== origin || profile.pathname.toLowerCase().replace(/\/$/, '') !== `/${account}`)
      return { error: 'the active X account changed' };

    const main = composer.closest('main, [role=main]');
    const fieldSelector = '[data-testid=tweetTextarea_0]';
    const buttonSelector = '[data-testid=tweetButtonInline]';
    const fields = main?.querySelectorAll(fieldSelector);
    const buttons = main?.querySelectorAll(buttonSelector);
    if (fields?.length !== 1 || buttons?.length !== 1 || !fields[0].isContentEditable ||
        !composer.contains(fields[0]) || !composer.contains(buttons[0]))
      return { error: 'the X composer changed' };
    const [field] = fields;
    const [button] = buttons;
    const enabled = () => !button.matches(':disabled') && !button.closest('[aria-disabled=true]');
    const fieldText = () => field.innerText.replace(/\u00a0/g, ' ');
    const visible = node => node.getClientRects().length > 0 && getComputedStyle(node).visibility === 'visible';
    const alerted = () => [...document.querySelectorAll('[data-testid=toast][role=alert], [data-testid=toast] [role=alert]'),
      ...composer.querySelectorAll('[role=alert]')].some(node => visible(node) && node.innerText.trim() &&
        !node.closest('[data-testid=toast]')?.querySelector('a[href*="/status/"]'));
    const otherDraft = () => composer.querySelector('[data-testid=cardPoll], [data-testid=quoteTweet]');
    const chosen = () => [...composer.querySelectorAll('input[type=file]')].flatMap(input => [...input.files]);
    const attachmentSelector = '[data-testid=attachments], [data-testid=mediaPreview], [data-testid=removeMedia]';
    if (alerted()) return { error: 'X displayed an alert in the composer or toast' };
    if (otherDraft()) return { error: 'the X composer already contains a draft' };
    if (mode === 'empty' && (fieldText().trim() || enabled()))
      return { error: 'the X composer already contains a draft' };
    if (mode !== 'empty' && (fieldText() !== text.replace(/\u00a0/g, ' ') || !visible(button)))
      return { error: 'the X composer text or Post button changed' };
    if ((mode !== 'click' || !image) && (composer.querySelector(attachmentSelector) || chosen().length))
      return { error: 'the X composer already contains media' };
    const inputs = image && composer.querySelectorAll(fileSelector);
    if (image && (inputs.length !== 1 || (mode !== 'click' && inputs[0].matches(':disabled, [aria-disabled=true]'))))
      return { error: 'the X composer needs exactly one usable image input' };
    if (mode !== 'click') return { ready: true };

    const inspectImage = () => {
      const groups = composer.querySelectorAll('[data-testid=attachments]');
      const previews = composer.querySelectorAll('[data-testid=mediaPreview]');
      if (!groups.length && !previews.length) return { waiting: true };
      const [group] = groups;
      let [preview] = previews;
      const attachmentError = { error: 'X did not show exactly one attachment preview' };
      if (groups.length !== 1 || previews.length > 1 || (preview && !group.contains(preview)) ||
          composer.querySelectorAll('[data-testid=removeMedia]').length > 1)
        return attachmentError;
      if (!preview) {
        // X Home can render its image preview as a role=group inside attachments.
        const mediaGroups = group.querySelectorAll('[role=group]');
        if (mediaGroups.length > 1 || group.querySelector('video, canvas')) return attachmentError;
        [preview] = mediaGroups;
      }
      const photos = group.querySelectorAll('img');
      if (!photos.length) return { waiting: true };
      if (photos.length !== 1 || !preview?.contains(photos[0]))
        return { error: 'X did not show exactly one image preview' };
      const [photo] = photos;
      if (!photo.complete || !visible(photo) || !enabled()) return { waiting: true };
      const source = photo.currentSrc;
      if (!photo.naturalWidth || !source.startsWith(`blob:${origin}/`))
        return { error: 'X did not expose a verifiable local image preview' };
      const [file, extra] = chosen();
      if (extra || (file && (file.name !== image.name || file.type !== image.mimeType || file.size !== image.size)))
        return { error: 'the selected X attachment differs from the requested image' };
      return { photo, source, file };
    };

    if (image) {
      const match = inspectImage();
      if (match.error || match.waiting) return match;
      const { photo, source, file } = match;
      const digest = async blob => Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256', await blob.arrayBuffer())),
        byte => byte.toString(16).padStart(2, '0')).join('');
      const preview = await fetch(source).then(response => response.blob()).catch(() => null);
      if (!preview) return { error: 'the X attachment preview could not be read for verification' };
      if (preview.size !== image.size || await digest(preview) !== image.sha256 ||
          (file && await digest(file) !== image.sha256))
        return { error: 'the X attachment preview bytes differ from --image-sha256' };
      const current = inspectImage();
      if (current.photo !== photo || current.source !== source || current.file !== file ||
          composer.querySelectorAll(fileSelector).length !== 1)
        return { error: 'the X attachment changed during verification' };
    }

    if (!composer.isConnected || !composer.contains(field) || !composer.contains(button) ||
        main.querySelectorAll(fieldSelector).length !== 1 || main.querySelectorAll(buttonSelector).length !== 1 ||
        location.origin !== origin || location.pathname !== '/home' ||
        document.querySelectorAll('[data-testid=AppTabBar_Profile_Link]').length !== 1 ||
        !profiles[0].isConnected || new URL(profiles[0].getAttribute('href') || '/', origin).href !== profile.href ||
        alerted() || otherDraft() || fieldText() !== text.replace(/\u00a0/g, ' ') || !visible(button) || !enabled())
      return { error: 'the X account or composer changed before submission' };
    const existing = [...document.querySelectorAll('[data-testid=toast] a[href]')]
      .map(link => new URL(link.href)).filter(url => url.origin === origin)
      .map(url => url.pathname.toLowerCase().replace(/\/$/, ''));
    button.click();
    return { existing };
  }, { mode, origin: task.origin, account: task.account, text: task.text, image: task.image, fileSelector: xFileSelector }, options());

  async function x() {
    if (task.phase === 'prepare') {
      const problem = await open('/home?lang=en');
      if (problem) return refuse(problem);
      step = 'read the active X account';
      const account = await xAccount();
      if (!account) return refuse('the active X account could not be identified');
      if (task.account && account.toLowerCase() !== task.account)
        return refuse('the active X account differs from --account');

      step = 'find the X Home composer';
      await xField().waitFor(options());
      await xButton().waitFor(options());
      if (!await xField().isEditable(options())) return refuse('the X composer is read-only');
      if (task.check) return result({ ready: true });

      const empty = await xReview('empty');
      if (empty.error) return result(empty);
      step = 'fill the X post field';
      await xField().fill(task.text, options());
      const prepared = await xReview('filled');
      if (prepared.error) return result(prepared);
      if (!await xButton().isEnabled(options()))
        return refuse('the X Post button is disabled after entering the text');
      return result(prepared);
    }

    if (task.phase === 'attach') {
      step = 'recheck the empty X media input';
      const ready = await xReview('filled');
      if (ready.error) return result(ready);
      step = 'attach the X image once';
      const { name, mimeType } = task.image;
      await xComposer().locator(xFileSelector).setInputFiles({ name, mimeType, buffer: Buffer.from(task.imageData, 'base64') }, options());
      return result({ attached: true });
    }

    step = 'verify the X composer and click Post once';
    const readyBy = Date.now() + wait();
    let posted = await xReview('click');
    while (posted.waiting && Date.now() < readyBy) {
      await new Promise(resolve => setTimeout(resolve, 120));
      posted = await xReview('click');
    }
    if (posted.error) return result(posted);
    if (posted.waiting) return refuse('X did not show one ready image attachment');

    step = 'confirm the new X post link';
    const confirmation = await page.waitForFunction(({ origin, account, existing }) => {
      for (const link of document.querySelectorAll('[data-testid="toast"] a[href]')) {
        const url = new URL(link.href);
        const match = /^\/([a-z0-9_]{1,15})\/status\/(\d+)\/?$/i.exec(url.pathname);
        if (match && url.origin === origin && match[1].toLowerCase() === account &&
            !existing.includes(url.pathname.toLowerCase().replace(/\/$/, '')))
          return { url: origin + '/' + match[1] + '/status/' + match[2] };
      }
      const alert = [...document.querySelectorAll('[data-testid=toast][role=alert], [data-testid=toast] [role=alert]')]
        .find(node => node.getClientRects().length && node.innerText.trim() &&
          !node.closest('[data-testid=toast]')?.querySelector('a[href*="/status/"]'));
      if (alert) return { error: 'X displayed an alert after clicking Post' };
      return false;
    }, { origin: task.origin, account: task.account, existing: posted.existing }, { timeout: wait(25000), polling: 120 });
    return result(await confirmation.jsonValue());
  }

  const studioAccount = () => {
    const url = new URL(page.url());
    return url.origin === task.origin ? /^\/channel\/(UC[\w-]{22})(?:\/|$)/.exec(url.pathname)?.[1] : undefined;
  };
  const upload = () => page.locator('ytcp-uploads-dialog');
  const fileInput = () => upload().locator('input[type=file]');
  const titleField = () => upload().locator('#title-textarea [contenteditable=true], #title-textarea[contenteditable=true]');
  const descriptionField = () => upload().locator('#description-textarea [contenteditable=true], #description-textarea[contenteditable=true]');
  const labels = {
    private: /^(?:private|非公開)$/i, unlisted: /^(?:unlisted|限定公開)$/i, public: /^(?:public|公開)$/i,
    kids: /^(?:yes, (?:it['’]s|it is) made for kids|はい、子ども向けです)$/i,
    general: /^(?:no, (?:it['’]s|it is) not made for kids|いいえ、子ども向けではありません)$/i,
  };

  async function chooseRadio(dialog, name) {
    const radio = dialog.getByRole('radio', { name });
    if (!await radio.isChecked(options())) await click(radio);
    if (!await radio.isChecked(options())) throw new Error('the provider left the requested radio button unchecked');
    return radio;
  }

  async function youtube() {
    if (task.phase === 'prepare') {
      const problem = await open('/?hl=en');
      if (problem) return refuse(problem);
      step = 'read the active YouTube Studio channel';
      await page.waitForURL(url => url.origin !== task.origin || /^\/channel\/UC[\w-]{22}(?:\/|$)/.test(url.pathname), options());
      const channel = studioAccount();
      if (!channel) return refuse('YouTube Studio did not open a signed-in channel');
      if (task.channel && channel !== task.channel)
        return refuse('the active YouTube Studio channel differs from --channel');

      step = 'open the YouTube Studio Create menu';
      await click(page.locator('ytcp-header').getByRole('button', { name: /^(?:create|作成)$/i }));
      step = 'open the YouTube Studio Upload videos menu item';
      const menuItem = page.locator('ytcp-text-menu').getByText(/^(?:upload videos|動画をアップロード)$/i);
      await menuItem.evaluate(node => node.click(), null, options());
      step = 'find the YouTube Studio file input';
      await fileInput().waitFor({ state: 'attached', ...options() });
      if (await fileInput().count() !== 1) return refuse('YouTube Studio exposed multiple upload fields');
      return result({ ready: true });
    }

    if (studioAccount() !== task.channel || await fileInput().count() !== 1)
      return refuse('the YouTube Studio channel or upload field changed before attaching the file');

    step = 'attach the video file once';
    await fileInput().setInputFiles(task.video, { timeout: wait(120000) });

    const dialog = upload();
    const title = titleField();
    const description = descriptionField();
    step = 'fill and verify the YouTube title and description';
    await title.fill(task.title, options());
    await description.fill(task.description, options());
    if (await title.innerText(options()) !== task.title ||
        (await description.innerText(options())).replace(/\u00a0/g, ' ') !== task.description.replace(/\u00a0/g, ' '))
      return refuse('the YouTube title or description differs from the requested metadata');
    step = 'choose the YouTube audience setting';
    await chooseRadio(dialog, task.kids ? labels.kids : labels.general);

    const visibility = dialog.getByRole('radio', { name: labels[task.visibility] });
    const next = dialog.getByRole('button', { name: /^(?:next|次へ)$/i });
    step = 'reach YouTube Visibility';
    for (let pageNumber = 0; pageNumber < 4; pageNumber++) {
      await visibility.or(next).filter({visible: true}).first().waitFor(options());
      if (await visibility.isVisible()) break;
      await click(next);
    }

    step = 'choose and verify YouTube visibility';
    if (studioAccount() !== task.channel) return refuse('the YouTube Studio channel changed during the upload');
    const selected = await chooseRadio(dialog, labels[task.visibility]);
    const done = dialog.getByRole('button', { name: task.visibility === 'public' ? /^(?:publish|公開)$/i : /^(?:save|保存)$/i });
    step = 'wait for YouTube to finish receiving the upload';
    await done.waitFor(options());
    await page.waitForFunction(() => {
      const dialog = document.querySelector('ytcp-uploads-dialog');
      const progress = dialog?.querySelector('ytcp-video-upload-progress');
      return progress && /\b(?:upload complete|processing|checks (?:running|complete)|finished processing)\b|アップロード(?:が)?完了|処理中|チェックが完了/i.test(progress.innerText) &&
        !/\buploading\b|アップロード中/i.test(progress.innerText);
    }, undefined, { timeout: wait(0x7fffffff), polling: 500 });
    if (studioAccount() !== task.channel || !await selected.isChecked(options()))
      return refuse('the YouTube Studio channel or visibility changed before saving');

    const share = page.locator('ytcp-video-share-dialog');
    if (await share.isVisible()) return refuse('an earlier YouTube sharing dialog is already open');
    step = 'save or publish the YouTube video once';
    await click(done, 30000);
    step = 'confirm YouTube saved the video and supplied its link';
    await share.getByText(/^(?:video (?:has been )?(?:published|saved|uploaded)(?: as (?:private|unlisted))?|動画を(?:公開|保存|アップロード)しました|動画が(?:公開|保存|アップロード)されました)$/i)
      .filter({visible: true}).first().waitFor({ timeout: wait(45000) });
    const link = await share.locator('a[href]').evaluateAll(links => {
      for (const anchor of links) {
        const url = new URL(anchor.href);
        let id;
        if (url.hostname === 'youtu.be') id = url.pathname.slice(1);
        if (['www.youtube.com', 'youtube.com'].includes(url.hostname)) {
          if (url.pathname === '/watch') id = url.searchParams.get('v');
          if (url.pathname.startsWith('/shorts/')) id = url.pathname.slice('/shorts/'.length);
        }
        if (id && /^[\w-]{11}$/.test(id)) return 'https://youtu.be/' + id;
      }
      return null;
    });
    if (!link) return refuse('the YouTube confirmation lacks a video link');
    return result({ url: link });
  }

  try {
    return await (task.provider === 'x' ? x() : youtube());
  } catch {
    return refuse('could not ' + step);
  }
}
