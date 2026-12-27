# Rebuild the embedded 32px tray masks on Windows. No runtime font dependency.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$bytes = [Collections.Generic.List[byte]]::new()
$white = [Drawing.Brushes]::White
$font = [Drawing.FontFamily]::new('Segoe UI')
# Mouse outline, solid mouse, wheel, offline outline, offline solid, slash, digits.
foreach ($item in @('outline','flat','wheel','empty','solid','slash') + (0..9) + 100) {
    $im = [Drawing.Bitmap]::new(32,32)
    $g = [Drawing.Graphics]::FromImage($im)
    $g.SmoothingMode = 'AntiAlias'
    $g.ScaleTransform(0.2,0.2)
    $p = [Drawing.Drawing2D.GraphicsPath]::new()
    $pen = [Drawing.Pen]::new($white,11)
    $pen.StartCap = $pen.EndCap = [Drawing.Drawing2D.LineCap]::Round
    if ($item -in 'outline','flat') {
        $p.AddBezier(80,6,131,6,148,35,148,87)
        $p.AddBezier(148,87,148,135,128,154,80,154)
        $p.AddBezier(80,154,32,154,12,135,12,87)
        $p.AddBezier(12,87,12,35,29,6,80,6)
        $p.CloseFigure()
        if ($item -eq 'flat') { $g.FillPath($white,$p) }
        else { $g.DrawPath($pen,$p); $g.DrawLine($pen,80,7,80,22) }
    } elseif ($item -eq 'wheel') {
        $pen.Width = 14
        $g.DrawLine($pen,80,24,80,43)
    } elseif ($item -in 'empty','solid') {
        $p.AddArc(9,39,32,32,180,90)
        $p.AddArc(101,39,32,32,270,90)
        $p.AddArc(101,89,32,32,0,90)
        $p.AddArc(9,89,32,32,90,90)
        $p.CloseFigure()
        if ($item -eq 'solid') { $g.FillPath($white,$p) }
        else { $g.DrawPath($pen,$p) }
        $g.DrawLine($pen,150,68,150,92)
    } elseif ($item -eq 'slash') {
        $pen.Width = 14
        $g.DrawLine($pen,33,19,111,141)
    } else {
        $p.AddString([string]$item,$font,1,100,[Drawing.Point]::Empty,[Drawing.StringFormat]::GenericTypographic)
        $r = $p.GetBounds()
        $w = if ($item -eq 100) {110} elseif ($item -eq 1) {30} else {45}
        $m = [Drawing.Drawing2D.Matrix]::new()
        $m.Translate((80-$w/2),65)
        $m.Scale(($w/$r.Width),(62/$r.Height))
        $m.Translate(-$r.X,-$r.Y)
        $p.Transform($m)
        $g.FillPath($white,$p)
        $m.Dispose()
    }
    for ($y=0; $y -lt 32; $y++) {
        for ($x=0; $x -lt 32; $x++) { $bytes.Add($im.GetPixel($x,$y).A) }
    }
    $pen.Dispose()
    $p.Dispose()
    $g.Dispose()
    $im.Dispose()
}
$font.Dispose()
[IO.File]::WriteAllBytes("$PSScriptRoot/../src/tray-masks.bin",$bytes.ToArray())
