import AppKit
// AppIcon-1024.png を生成（PNGはリポジトリに置かずビルド時に作る）
let size = 1024
let img = NSImage(size: NSSize(width: size, height: size))
img.lockFocus()
NSColor(red: 0.98, green: 0.965, blue: 0.933, alpha: 1).setFill() // 生成り #FAF6EE
NSRect(x: 0, y: 0, width: size, height: size).fill()
let green = NSColor(red: 0.373, green: 0.478, blue: 0.369, alpha: 1) // #5F7A5E
let brown = NSColor(red: 0.651, green: 0.486, blue: 0.322, alpha: 1) // 巣の茶
green.setFill()
NSBezierPath(ovalIn: NSRect(x: 300, y: 330, width: 430, height: 430)).fill() // 体
NSBezierPath(ovalIn: NSRect(x: 520, y: 640, width: 250, height: 250)).fill() // 頭
NSColor(red: 0.98, green: 0.965, blue: 0.933, alpha: 1).setFill()
NSBezierPath(ovalIn: NSRect(x: 380, y: 350, width: 260, height: 300)).fill() // お腹
brown.setFill()
let nest = NSBezierPath()
nest.move(to: NSPoint(x: 220, y: 360))
nest.curve(to: NSPoint(x: 810, y: 360), controlPoint1: NSPoint(x: 400, y: 180), controlPoint2: NSPoint(x: 640, y: 180))
nest.curve(to: NSPoint(x: 220, y: 360), controlPoint1: NSPoint(x: 640, y: 260), controlPoint2: NSPoint(x: 400, y: 260))
nest.fill()
img.unlockFocus()
guard let tiff = img.tiffRepresentation,
      let rep = NSBitmapImageRep(data: tiff),
      let png = rep.representation(using: .png, properties: [:]) else { exit(1) }
try png.write(to: URL(fileURLWithPath: CommandLine.arguments[1]))
