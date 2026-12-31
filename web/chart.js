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
  const pts=d.points.filter(hasBatteryReading);
  if(!pts.length){ctx.fillStyle=appearance.colors.sub;ctx.fillText('暂无数据',pad,pad);return}
  const t0=pts[0].t,t1=pts[pts.length-1].t||t0+1;
  const x=t=>pad+(t-t0)/(t1-t0||1)*(W-pad*2);
  const y=v=>H-pad-(v/100)*(H-pad*2);
  ctx.strokeStyle=appearance.colors.line;ctx.lineWidth=1;
  for(let v=0;v<=100;v+=25){ctx.beginPath();ctx.moveTo(pad,y(v));ctx.lineTo(W-pad,y(v));ctx.stroke();
    ctx.fillStyle=appearance.colors.sub;ctx.fillText(v+'%',6,y(v)+4)}
  drawBatteryTrace(ctx,d.points,x,y,t1-t0);
}
fetch('/history?hours='+cv.dataset.hours).then(r=>r.json()).then(draw).catch(e=>{
  document.getElementById('c').outerHTML='<pre>加载失败：'+e+'</pre>';
});
