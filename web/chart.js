const cv=document.getElementById('c'),ctx=cv.getContext('2d');
function draw(d){
  cv.redrawTheme=()=>draw(d);
  const dpr=window.devicePixelRatio||1;
  const W=cv.clientWidth,H=cv.clientHeight;
  // 用 setTransform 而不是 scale：重复绘制时才不会把缩放累乘上去
  cv.width=Math.round(W*dpr);cv.height=Math.round(H*dpr);
  ctx.setTransform(dpr,0,0,dpr,0,0);
  ctx.clearRect(0,0,W,H);
  const pad=32;
  const pts=d.points.filter(p=>p.level!==null);
  if(!pts.length){ctx.fillStyle=appearance.colors.sub;ctx.fillText('暂无数据',pad,pad);return}
  const t0=pts[0].t,t1=pts[pts.length-1].t||t0+1;
  const x=t=>pad+(t-t0)/(t1-t0||1)*(W-pad*2);
  const y=v=>H-pad-(v/100)*(H-pad*2);
  ctx.strokeStyle=appearance.colors.line;ctx.lineWidth=1;
  for(let v=0;v<=100;v+=25){ctx.beginPath();ctx.moveTo(pad,y(v));ctx.lineTo(W-pad,y(v));ctx.stroke();
    ctx.fillStyle=appearance.colors.sub;ctx.fillText(v+'%',6,y(v)+4)}
  // 超过约 3 个采样间隔就断开：程序停机几天时不会拉出一条假直线
  const gapLimit=Math.max(1,(t1-t0)/Math.max(1,pts.length))*3;
  for(let i=1;i<pts.length;i++){
    const a=pts[i-1],b=pts[i];
    if(b.t-a.t>gapLimit)continue;
    ctx.beginPath();ctx.moveTo(x(a.t),y(a.level));ctx.lineTo(x(b.t),y(b.level));
    ctx.setLineDash(b.wired?[4,3]:[]);
    ctx.strokeStyle=b.wired?appearance.colors.orange:appearance.colors.accent;ctx.lineWidth=1.5;ctx.stroke();
  }
  ctx.setLineDash([]);
  // 孤立点（前后都断开）用淡色圆点标出，否则它在图上什么都看不到
  ctx.fillStyle='rgba('+appearance.colors.rgb+',.45)';
  for(let i=0;i<pts.length;i++){
    const a=pts[i-1],b=pts[i+1];
    const gapA=!a||pts[i].t-a.t>gapLimit;
    const gapB=!b||b.t-pts[i].t>gapLimit;
    if(gapA&&gapB){ctx.beginPath();ctx.arc(x(pts[i].t),y(pts[i].level),1.8,0,Math.PI*2);ctx.fill();}
  }
}
fetch('/history?hours='+cv.dataset.hours).then(r=>r.json()).then(draw).catch(e=>{
  document.getElementById('c').outerHTML='<pre>加载失败：'+e+'</pre>';
});
