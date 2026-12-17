// The app launcher every mock site shows bottom left: links to the other
// sites, which share one origin (and so one localStorage).
(() => {
  const APPS = [
    ['Chat', '/chat/', 'Northwind chat'],
    ['Calendar', '/calendar/', 'Calendar'],
    ['Linkfolk', '/people/', 'Linkfolk people search'],
    ['Brightmart', '/shop/', 'Brightmart shop'],
    ['Boards', '/board/', 'Taskboard boards'],
  ];
  const css = document.createElement('style');
  css.textContent = `
    #__apps { position: fixed; left: 12px; bottom: 12px; z-index: 50; font: 13px -apple-system, "Segoe UI", Helvetica, Arial, sans-serif; }
    #__apps > button { width: 64px; height: 30px; border-radius: 15px; border: 1px solid #c4c7c5; background: #fff; color: #1f1f1f; cursor: pointer; box-shadow: 0 1px 4px rgba(0,0,0,.2); font: inherit; font-weight: 600; }
    #__apps .m { display: none; position: absolute; bottom: 36px; left: 0; background: #fff; border-radius: 10px; box-shadow: 0 6px 20px rgba(0,0,0,.28); padding: 6px; width: 200px; }
    #__apps .m.on { display: block; }
    #__apps .m a { display: block; padding: 7px 10px; border-radius: 6px; color: #1f1f1f; text-decoration: none; }
    #__apps .m a:hover { background: #eef2f7; }
    #__apps .m small { display: block; color: #666; font-size: 11px; }`;
  const box = document.createElement('div');
  box.id = '__apps';
  const btn = document.createElement('button');
  btn.textContent = 'Apps';
  btn.setAttribute('aria-label', 'Apps');
  const menu = document.createElement('div');
  menu.className = 'm';
  for (const [name, href, desc] of APPS) {
    const a = document.createElement('a');
    a.href = href;
    a.textContent = name;
    const s = document.createElement('small');
    s.textContent = desc;
    a.append(s);
    menu.append(a);
  }
  btn.onclick = (e) => { e.stopPropagation(); menu.classList.toggle('on'); };
  document.addEventListener('click', () => menu.classList.remove('on'));
  box.append(menu, btn);
  document.head.append(css);
  document.body.append(box);
})();
