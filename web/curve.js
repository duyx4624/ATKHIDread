function hasBatteryReading(p){
  return p.level!=null&&p.link!=='offline';
}

function batteryColor(p){
  const c=appearance.colors;
  return p.wired?c.charge:p.level<20?c.low:c.accent;
}

function drawBatteryTrace(ctx,points,x,y,span,{compact=false,daily=false,markers=true}={}){
  const colors=appearance.colors;
  const gapLimit=daily?26*3600:Math.min(6*3600,3*Math.max(60,span/Math.max(1,points.length)));
  const top=y(100),base=y(0);
  const area=new Path2D(),wireless=new Path2D(),wired=new Path2D(),gaps=new Path2D();
  const bolts=[],lows=[];
  let low;
  let prev,first,missing=false;
  for(const p of points){
    if(!hasBatteryReading(p)){missing=true;continue;}
    const px=x(p.t),py=y(p.level);
    // 每段低电量只标一次最低值，避免短暂低点被紧随其后的有线线段遮住。
    const level=p.min??p.level;
    if(!p.wired&&level<20){
      if(!low||level<=low.level)low={px,level};
    }else if(low){
      lows.push(low);
      low=null;
    }
    if((p.wired&&!prev?.wired)||p.plugged){
      if(!bolts.length||px-bolts.at(-1)>22)bolts.push(px);
    }
    if(!prev){
      first=p;
      area.moveTo(px,base);
      area.lineTo(px,py);
    }else{
      const gap=missing||p.t-prev.t>gapLimit;
      const path=gap?gaps:p.wired?wired:wireless;
      path.moveTo(x(prev.t),y(prev.level));
      // 水平段维持上次实测值，遇到新读数才更新。缺测区间只用虚线示意趋势。
      if(!gap&&!p.wired){
        path.lineTo(px,y(prev.level));
        area.lineTo(px,y(prev.level));
      }
      path.lineTo(px,py);
      area.lineTo(px,py);
    }
    prev=p;
    missing=false;
  }
  if(!prev)return;
  if(low)lows.push(low);
  ctx.save();
  area.lineTo(x(prev.t),base);
  area.closePath();
  const fill=ctx.createLinearGradient(0,top,0,base);
  fill.addColorStop(0,'rgba('+colors.rgb+',.17)');
  fill.addColorStop(1,'rgba('+colors.rgb+',.015)');
  ctx.fillStyle=fill;
  ctx.fill(area);
  ctx.lineJoin='round';
  ctx.lineCap='round';
  ctx.setLineDash([4,4]);
  ctx.strokeStyle=colors.gap;
  ctx.lineWidth=compact?1.5:1.9;
  ctx.stroke(gaps);
  ctx.setLineDash([]);
  const line=ctx.createLinearGradient(0,top,0,base);
  line.addColorStop(.8,colors.accent);
  line.addColorStop(.801,colors.low);
  ctx.strokeStyle=line;
  ctx.lineWidth=compact?2:2.5;
  ctx.stroke(wireless);
  ctx.strokeStyle=colors.charge;
  ctx.stroke(wired);
  if(first===prev){
    ctx.fillStyle=batteryColor(first);
    ctx.beginPath();ctx.arc(x(first.t),y(first.level),2.5,0,Math.PI*2);ctx.fill();
  }
  if(markers){
    ctx.fillStyle=colors.low;
    ctx.font='600 11px system-ui';
    ctx.textAlign='center';
    let lastLabel=-Infinity;
    for(const {px,level} of lows){
      const py=y(level);
      ctx.fillRect(px-3,py-1.5,6,3);
      if(!compact&&px-lastLabel>38&&py+15<base+3){
        ctx.fillText(level+'%',px,py+15);
        lastLabel=px;
      }
    }
    for(const px of bolts){
      ctx.save();
      ctx.translate(px,top-13);
      if(compact)ctx.scale(.8,.8);
      ctx.fillStyle=colors.charge;
      ctx.beginPath();ctx.arc(0,0,9,0,Math.PI*2);ctx.fill();
      ctx.fillStyle=colors.contrast;
      ctx.beginPath();ctx.moveTo(2,-6);ctx.lineTo(-4,1);ctx.lineTo(0,1);
      ctx.lineTo(-2,6);ctx.lineTo(4,-1);ctx.lineTo(0,-1);ctx.closePath();ctx.fill();
      ctx.restore();
    }
  }
  ctx.restore();
}
