// The documentation and all code samples are usable without scripting.
if (navigator.clipboard?.writeText) {
  for (const pre of document.querySelectorAll('pre')) {
    const block = document.createElement('div');
    block.className = 'snippet';
    pre.before(block);
    block.append(pre);
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = 'Copy';
    button.setAttribute('aria-live', 'polite');
    block.append(button);
    let reset;
    button.addEventListener('click', async () => {
      clearTimeout(reset);
      try {
        await navigator.clipboard.writeText(pre.textContent);
        button.textContent = 'Copied';
      } catch {
        button.textContent = 'Select text to copy';
      }
      reset = setTimeout(() => { button.textContent = 'Copy'; }, 2400);
    });
  }
}
