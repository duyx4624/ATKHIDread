/* 在首屏绘制前确定主题。存储不可用时仍可在本页切换。 */
const appearance=(()=>{
  const root=document.documentElement;
  const system=matchMedia('(prefers-color-scheme: dark)');
  const reduced=matchMedia('(prefers-reduced-motion: reduce)');
  const key='hidread.theme';
  const modes=['system','light','dark'];
  let mode='system', transition;
  const colors={};
  function apply(value){
    mode=modes.includes(value)?value:'system';
    root.dataset.theme=mode==='system'?(system.matches?'dark':'light'):mode;
    const css=getComputedStyle(root);
    for(const name of ['accent','orange','sub','line','faint','text','contrast','range','red','rgb','charge','low','gap']){
      colors[name]=css.getPropertyValue('--'+name).trim();
    }
    document.querySelectorAll('.themes button').forEach(b=>{
      b.setAttribute('aria-pressed',String(b.dataset.mode===mode));
    });
    document.querySelectorAll('canvas').forEach(cv=>cv.redrawTheme?.());
  }
  try{mode=localStorage.getItem(key)}catch{}
  apply(mode);
  system.addEventListener('change',()=>{if(mode==='system')apply(mode)});
  window.addEventListener('storage',e=>{if(e.key===key||e.key===null)apply(e.newValue)});
  function choose(e){
    const b=e.currentTarget, next=b.dataset.mode;
    if(next===mode)return;
    try{localStorage.setItem(key,next)}catch{}
    const target=next==='system'?(system.matches?'dark':'light'):next;
    if(reduced.matches||!document.startViewTransition||target===root.dataset.theme){
      apply(next);return;
    }
    const rect=b.getBoundingClientRect();
    const x=e.detail?e.clientX:rect.left+rect.width/2;
    const y=e.detail?e.clientY:rect.top+rect.height/2;
    const radius=Math.hypot(Math.max(x,innerWidth-x),Math.max(y,innerHeight-y));
    transition?.skipTransition();
    transition=document.startViewTransition(()=>apply(next));
    transition.ready.then(()=>{
      root.animate({clipPath:[0,radius].map(r=>'circle('+r+'px at '+x+'px '+y+'px)')},
        {duration:360,easing:'ease-out',pseudoElement:'::view-transition-new(root)'});
    },()=>{});
  }
  document.addEventListener('DOMContentLoaded',()=>{
    const group=document.createElement('div');
    group.className='themes';
    group.setAttribute('role','group');
    group.setAttribute('aria-label','页面主题');
    const icons=[
      '<rect x="3" y="4" width="18" height="13" rx="2"/><path d="M8 21h8m-4-4v4"/>',
      '<circle cx="12" cy="12" r="4"/><path d="M12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.4 1.4m11.2 11.2L19 19M5 19l1.4-1.4M17.6 6.4 19 5"/>',
      '<path d="M20.6 14A9 9 0 0 1 10 3.4 9 9 0 1 0 20.6 14Z"/>'
    ];
    modes.forEach((m,i)=>{
      const b=document.createElement('button');
      b.type='button';
      b.title=['跟随系统','浅色模式','深色模式'][i];
      b.setAttribute('aria-label',b.title);
      b.setAttribute('aria-pressed',String(m===mode));
      b.dataset.mode=m;
      b.innerHTML='<svg aria-hidden="true" width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">'+icons[i]+'</svg>';
      b.onclick=choose;
      group.append(b);
    });
    document.querySelector('header').append(group);
  });
  return {colors};
})();
