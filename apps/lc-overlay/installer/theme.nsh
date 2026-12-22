; Look of the installer's window: the dark palette of the LiveChat charter
; (docs/brand/README.md), drawn over the standard Windows controls.
;
; The buttons and the check boxes stay real Windows controls, with their text,
; their keyboard behaviour and their accessible name: only their painting is
; replaced, through the NM_CUSTOMDRAW notification they send to nsDialogs.
;
; Positions and sizes are pixels at 100 % zoom, scaled to the screen by ${Px}.
; Every function exists twice, for the installer and for the uninstaller:
; NSIS keeps the two apart (`un.` prefix).

; Palette, RRGGBB as SetCtlColors reads it.
!define COLOR_BG "171B25"
!define COLOR_TEXT "E9EBF3"
!define COLOR_SOFT "A3ABC2"
!define COLOR_FAINT "8B95AD"
!define COLOR_RED "EC6A70"

; The same palette for GDI (0xBBGGRR).
!define GDI_BG 0x251B17
!define GDI_TEXT 0xF3EBE9
!define GDI_SOFT 0xC2ABA3
!define GDI_BLUE 0xF5A87F
!define GDI_BLUE_INK 0x331A10
!define GDI_TRACK 0x4C3830

; And for GDI+ (0xAARRGGBB).
!define ARGB_SURFACE 0xFF262C3C
!define ARGB_HOVER 0xFF30384C
!define ARGB_LINE 0xFF3A4259
!define ARGB_FIELD_LINE 0xFF737D98
!define ARGB_TEXT 0xFFE9EBF3
!define ARGB_BLUE 0xFF7FA8F5
!define ARGB_BLUE_HOVER 0xFF9BBCF8
!define ARGB_BLUE_INK 0xFF101A33
!define ARGB_RED 0xFFEC6A70
!define ARGB_RED_HOVER 0xFFF28A8F

; Size of the window's content.
!define WINDOW_W 460
!define WINDOW_H 364
; Left and right margins of the content, and what they leave.
!define MARGIN 32
!define CONTENT_W 396
; Bottom band of the window, where the buttons sit.
!define BUTTON_Y 300
!define BUTTON_H 36

!define /ifndef NM_CUSTOMDRAW -12
!define /ifndef WM_QUERYUISTATE 0x0129
!define /ifndef PBM_SETBARCOLOR 0x0409
!define /ifndef PBM_SETBKCOLOR 0x2001
!define CDDS_PREPAINT 1
!define LINE_THIN 0x3F800000 ; 1 pixel, as a float
!define CDRF_SKIPDEFAULT 4
!define CDIS_DISABLED 0x04
!define CDIS_FOCUS 0x10
!define CDIS_HOT 0x40
!define DT_LEFT_MIDDLE 0x0824 ; DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX
!define DT_CENTER_MIDDLE 0x0825 ; and DT_CENTER
!define DT_RIGHT_MIDDLE 0x0826 ; and DT_RIGHT
!define DT_PATH_ELLIPSIS 0x4000
!define DT_CALCRECT 0x0400

Var Theme.Dpi
Var Theme.Brush ; window colour, for GDI
Var Theme.Font
Var Theme.FontSmall
Var Theme.FontTitle
Var Theme.ThickLine ; width of a 2 pixel line once scaled, as a float
Var Theme.Page ; dialog of the current page
Var Theme.Subtitle ; line under its title
Var Theme.Step ; what the progress page is doing

; Arguments of ThemeRoundRect.
Var Shape.Graphics
Var Shape.X
Var Shape.Y
Var Shape.W
Var Shape.H
Var Shape.Radius
Var Shape.Fill
Var Shape.Line
Var Shape.LineWidth

; Arguments of a paint notification.
Var Paint.Control
Var Paint.Code
Var Paint.Info

; Scratch of the placement macros.
Var Place.X
Var Place.Y
Var Place.W
Var Place.H

!macro _Px OUT VALUE
  IntOp ${OUT} ${VALUE} * $Theme.Dpi
  IntOp ${OUT} ${OUT} / 96
!macroend
!define Px "!insertmacro _Px"

!macro _Place X Y W H
  ${Px} $Place.X ${X}
  ${Px} $Place.Y ${Y}
  ${Px} $Place.W ${W}
  ${Px} $Place.H ${H}
!macroend
!define Place "!insertmacro _Place"

!macro _ThemeFont OUT SIZE WEIGHT
  ${Px} $0 ${SIZE}
  IntOp $0 0 - $0 ; negative: height of the characters, without their spacing
  System::Call 'gdi32::CreateFontW(i r0, i 0, i 0, i 0, i ${WEIGHT}, i 0, i 0, i 0, i 1, i 0, i 0, i 5, i 0, w r1) p.s'
  Pop ${OUT}
!macroend

; Text on the current page. OUT receives the control.
!macro _ThemeLabel OUT X Y W H FONT COLOR TEXT
  ${Place} ${X} ${Y} ${W} ${H}
  Push `${TEXT}`
  System::Call 'user32::CreateWindowExW(i 0, w "STATIC", w s, i ${WS_CHILD}|${WS_VISIBLE}|${SS_NOPREFIX}, i $Place.X, i $Place.Y, i $Place.W, i $Place.H, p $Theme.Page, p 0, p 0, p 0) p.s'
  Pop ${OUT}
  SendMessage ${OUT} ${WM_SETFONT} ${FONT} 0
  SetCtlColors ${OUT} "${COLOR}" "${COLOR_BG}"
!macroend
!define ThemeLabel "!insertmacro _ThemeLabel"

; Button of the current page (nsDialogs page). ROLE: primary, secondary, danger or folder.
!macro _ThemeButton OUT ROLE X Y W H TEXT ON_CLICK
  ${Place} ${X} ${Y} ${W} ${H}
  nsDialogs::CreateControl BUTTON ${WS_CHILD}|${WS_VISIBLE}|${WS_TABSTOP}|${BS_PUSHBUTTON} 0 $Place.X $Place.Y $Place.W $Place.H `${TEXT}`
  Pop ${OUT}
  nsDialogs::SetUserData ${OUT} ${ROLE}
  SendMessage ${OUT} ${WM_SETFONT} $Theme.Font 0
  ${NSD_OnNotify} ${OUT} ${THEME_UN}ThemePaint
  ${NSD_OnClick} ${OUT} ${ON_CLICK}
!macroend
!define ThemeButton "!insertmacro _ThemeButton"

; Check box of the current page, ticked when CHECKED is 1.
!macro _ThemeCheck OUT X Y W H TEXT CHECKED
  ${Place} ${X} ${Y} ${W} ${H}
  nsDialogs::CreateControl BUTTON ${WS_CHILD}|${WS_VISIBLE}|${WS_TABSTOP}|${BS_AUTOCHECKBOX} 0 $Place.X $Place.Y $Place.W $Place.H `${TEXT}`
  Pop ${OUT}
  nsDialogs::SetUserData ${OUT} check
  SendMessage ${OUT} ${WM_SETFONT} $Theme.Font 0
  SendMessage ${OUT} ${BM_SETCHECK} ${CHECKED} 0
  ${NSD_OnNotify} ${OUT} ${THEME_UN}ThemePaint
!macroend
!define ThemeCheck "!insertmacro _ThemeCheck"

!macro _RoundRect X Y W H RADIUS FILL LINE LINE_WIDTH
  StrCpy $Shape.X ${X}
  StrCpy $Shape.Y ${Y}
  StrCpy $Shape.W ${W}
  StrCpy $Shape.H ${H}
  ${Px} $Shape.Radius ${RADIUS}
  StrCpy $Shape.Fill ${FILL}
  StrCpy $Shape.Line ${LINE}
  StrCpy $Shape.LineWidth ${LINE_WIDTH}
  Call ${THEME_UN}ThemeRoundRect
!macroend
!define RoundRect "!insertmacro _RoundRect"

; Text of the painted control, or TEXT when it is not empty.
!macro _PaintText HDC LEFT TOP RIGHT BOTTOM COLOR FLAGS TEXT
  Push `${TEXT}`
  Exch $R9
  ${If} $R9 == ""
    System::Call 'user32::GetWindowTextW(p $Paint.Control, w .R9, i 1024)'
  ${EndIf}
  System::Call 'gdi32::SetTextColor(p ${HDC}, i ${COLOR})'
  System::Call '*(i ${LEFT}, i ${TOP}, i ${RIGHT}, i ${BOTTOM}) p.R8'
  System::Call 'user32::DrawTextW(p ${HDC}, w R9, i -1, p R8, i ${FLAGS})'
  System::Free $R8
  Pop $R9
!macroend
!define PaintText "!insertmacro _PaintText"

; SetWindowPos flags used in this file: 0x14 keeps the depth and the focus
; (SWP_NOZORDER | SWP_NOACTIVATE), 0x54 also shows the window, 0x94 hides it.

; Hides a standard control of the outer window, and moves it away: NSIS shows
; Back again on every page after the first.
!macro _HideOuter ID
  GetDlgItem $0 $HWNDPARENT ${ID}
  System::Call 'user32::SetWindowPos(p r0, p 0, i -200, i -200, i 1, i 1, i 0x94)'
!macroend

!macro THEME_FUNCTIONS UN
!define /redef THEME_UN "${UN}"

; Prepares the outer window: size, colour, title bar, fonts. The standard
; controls around the page (header, separators, Back/Next/Cancel) go away: the
; pages draw their own buttons, which press the hidden standard ones.
Function ${UN}ThemeInit
  System::Store S
  System::Call 'user32::GetDC(p 0) p.r0'
  System::Call 'gdi32::GetDeviceCaps(p r0, i 88) i.r1' ; LOGPIXELSX
  System::Call 'user32::ReleaseDC(p 0, p r0)'
  StrCpy $Theme.Dpi $1

  System::Call '*(i 1, p 0, i 0, i 0) p.r1' ; GdiplusStartupInput
  System::Call 'gdiplus::GdiplusStartup(*p .r0, p r1, p 0)'
  System::Free $1
  System::Call 'gdi32::CreateSolidBrush(i ${GDI_BG}) p.r0'
  StrCpy $Theme.Brush $0

  ${If} $Theme.Dpi >= 192
    StrCpy $Theme.ThickLine 0x40800000 ; 4
  ${ElseIf} $Theme.Dpi >= 144
    StrCpy $Theme.ThickLine 0x40400000 ; 3
  ${Else}
    StrCpy $Theme.ThickLine 0x40000000 ; 2
  ${EndIf}

  StrCpy $1 "Segoe UI"
  !insertmacro _ThemeFont $Theme.Font 14 400
  !insertmacro _ThemeFont $Theme.FontSmall 13 400
  !insertmacro _ThemeFont $Theme.FontTitle 22 600

  ; Dark title bar (Windows 10 2004) in the colour of the page (Windows 11).
  ; Older versions refuse the attribute and keep their usual title bar.
  System::Call 'dwmapi::DwmSetWindowAttribute(p $HWNDPARENT, i 20, *i 1, i 4)'
  System::Call 'dwmapi::DwmSetWindowAttribute(p $HWNDPARENT, i 35, *i ${GDI_BG}, i 4)'
  ; Lets the one standard button we show (progress page) use its dark look.
  System::Call 'uxtheme::#135(i 2)'
  SetCtlColors $HWNDPARENT "" "${COLOR_BG}"

  ; Hidden, the standard buttons stay enabled: our buttons, Enter, Escape and
  ; the title bar's close button go through them.
  !insertmacro _HideOuter 1
  !insertmacro _HideOuter 2
  !insertmacro _HideOuter 3
  !insertmacro _HideOuter 1028
  !insertmacro _HideOuter 1034
  !insertmacro _HideOuter 1035
  !insertmacro _HideOuter 1036
  !insertmacro _HideOuter 1037
  !insertmacro _HideOuter 1038
  !insertmacro _HideOuter 1039
  !insertmacro _HideOuter 1045
  !insertmacro _HideOuter 1256

  ; Outer size = content + frame, centred on the work area.
  ${Px} $2 ${WINDOW_W}
  ${Px} $3 ${WINDOW_H}
  System::Call '*(i, i, i, i) p.r9'
  System::Call 'user32::GetWindowRect(p $HWNDPARENT, p r9)'
  System::Call '*$9(i.r4, i.r5, i.r6, i.r7)'
  IntOp $6 $6 - $4
  IntOp $7 $7 - $5
  System::Call 'user32::GetClientRect(p $HWNDPARENT, p r9)'
  System::Call '*$9(i, i, i.r4, i.r5)'
  IntOp $6 $6 - $4
  IntOp $7 $7 - $5
  IntOp $6 $6 + $2 ; outer width
  IntOp $7 $7 + $3 ; outer height
  System::Call 'user32::SystemParametersInfoW(i 48, i 0, p r9, i 0)' ; SPI_GETWORKAREA
  System::Call '*$9(i.r0, i.r1, i.r4, i.r5)'
  System::Free $9
  IntOp $0 $0 + $4
  IntOp $0 $0 - $6
  IntOp $0 $0 / 2
  IntOp $1 $1 + $5
  IntOp $1 $1 - $7
  IntOp $1 $1 / 2
  System::Call 'user32::SetWindowPos(p $HWNDPARENT, p 0, i r0, i r1, i r6, i r7, i 0x14)'

  ; The page fills the window (1018 marks where NSIS puts it).
  GetDlgItem $0 $HWNDPARENT 1018
  System::Call 'user32::SetWindowPos(p r0, p 0, i 0, i 0, i r2, i r3, i 0x14)'
  System::Store L
FunctionEnd

; Logo, title and line under it, the same on every page.
; Stack: title, subtitle. The logo's margins are part of its icon, whose tile
; has the colour of the window.
Function ${UN}ThemeHeader
  Exch $1 ; subtitle
  Exch
  Exch $0 ; title
  Push $2
  Push $3
  ${Place} 14 14 80 80
  System::Call 'user32::CreateWindowExW(i 0, w "STATIC", w "", i ${WS_CHILD}|${WS_VISIBLE}|${SS_ICON}|${SS_REALSIZECONTROL}, i $Place.X, i $Place.Y, i $Place.W, i $Place.H, p $Theme.Page, p 0, p 0, p 0) p.r2'
  SetCtlColors $2 "" "${COLOR_BG}"
  System::Call 'kernel32::GetModuleHandleW(p 0) p.r3'
  System::Call 'comctl32::LoadIconWithScaleDown(p r3, p 103, i $Place.W, i $Place.H, *p.r3) i'
  SendMessage $2 ${STM_SETIMAGE} ${IMAGE_ICON} $3
  ${ThemeLabel} $2 98 28 330 32 $Theme.FontTitle ${COLOR_TEXT} $0
  ${ThemeLabel} $Theme.Subtitle 99 60 330 20 $Theme.Font ${COLOR_SOFT} $1
  Pop $3
  Pop $2
  Pop $0
  Pop $1
FunctionEnd

; Starts a page made of our own controls.
Function ${UN}ThemePage
  nsDialogs::Create 1018
  Pop $Theme.Page
  ${If} $Theme.Page == error
    Abort
  ${EndIf}
  SetCtlColors $Theme.Page "" "${COLOR_BG}"
FunctionEnd

; Next page (or the end), as the standard Next button does.
Function ${UN}ThemeNext
  System::Call 'user32::PostMessageW(p $HWNDPARENT, i ${WM_COMMAND}, p 1, p 0)'
FunctionEnd

; Click handlers find the clicked control on the stack.
Function ${UN}ThemeOnNext
  Pop $Paint.Control
  Call ${UN}ThemeNext
FunctionEnd

Function ${UN}ThemeOnCancel
  Pop $Paint.Control
  System::Call 'user32::PostMessageW(p $HWNDPARENT, i ${WM_COMMAND}, p 2, p 0)'
FunctionEnd

; Page that shows the files being copied or removed: NSIS builds it itself, so
; its controls are moved and coloured rather than created.
; Stack: title, subtitle.
Function ${UN}ThemeProgress
  FindWindow $Theme.Page "#32770" "" $HWNDPARENT
  SetCtlColors $Theme.Page "" "${COLOR_BG}"
  Call ${UN}ThemeHeader
  System::Store S
  ; The bottom band stays to the outer window, for the button of ThemeFailure.
  ${Place} 0 0 ${WINDOW_W} ${BUTTON_Y}
  System::Call 'user32::SetWindowPos(p $Theme.Page, p 0, i 0, i 0, i $Place.W, i $Place.H, i 0x14)'

  GetDlgItem $0 $Theme.Page 1027 ; details button
  ShowWindow $0 ${SW_HIDE}
  GetDlgItem $0 $Theme.Page 1016 ; details list
  ShowWindow $0 ${SW_HIDE}

  GetDlgItem $0 $Theme.Page 1004 ; progress bar
  ; Only the flat style takes our colours.
  System::Call 'uxtheme::SetWindowTheme(p r0, w " ", w " ")'
  System::Call 'user32::GetWindowLongW(p r0, i ${GWL_STYLE}) i.r1'
  IntOp $1 $1 & 0xFF7FFFFF ; no WS_BORDER
  System::Call 'user32::SetWindowLongW(p r0, i ${GWL_STYLE}, i r1)'
  System::Call 'user32::SetWindowLongW(p r0, i ${GWL_EXSTYLE}, i 0)'
  SendMessage $0 ${PBM_SETBARCOLOR} 0 ${GDI_BLUE}
  SendMessage $0 ${PBM_SETBKCOLOR} 0 ${GDI_TRACK}
  ${Place} ${MARGIN} 150 ${CONTENT_W} 6
  System::Call 'user32::SetWindowPos(p r0, p 0, i $Place.X, i $Place.Y, i $Place.W, i $Place.H, i 0x34)'

  GetDlgItem $0 $Theme.Page 1006
  StrCpy $Theme.Step $0
  SendMessage $0 ${WM_SETFONT} $Theme.FontSmall 0
  SetCtlColors $0 "${COLOR_FAINT}" "${COLOR_BG}"
  ; Three lines, wrapped: the reason of a failure is written here.
  System::Call 'user32::GetWindowLongW(p r0, i ${GWL_STYLE}) i.r1'
  IntOp $1 $1 & 0xFFFFFFF0
  System::Call 'user32::SetWindowLongW(p r0, i ${GWL_STYLE}, i r1)'
  ${Place} ${MARGIN} 168 ${CONTENT_W} 60
  System::Call 'user32::SetWindowPos(p r0, p 0, i $Place.X, i $Place.Y, i $Place.W, i $Place.H, i 0x14)'

  System::Store L
FunctionEnd

; Turns the progress page into a failure page: NSIS stays on it, with its
; Cancel button (renamed « Fermer » by MiscButtonText) as the way out.
; Stack: subtitle. The caller then stops with Abort and the reason.
Function ${UN}ThemeFailure
  Exch $0
  ${IfNot} ${Silent}
    ${NSD_SetText} $Theme.Subtitle $0
    SetCtlColors $Theme.Subtitle "${COLOR_RED}" "${COLOR_BG}"
    SetCtlColors $Theme.Step "${COLOR_TEXT}" "${COLOR_BG}"
    GetDlgItem $0 $HWNDPARENT 2
    SendMessage $0 ${WM_SETFONT} $Theme.Font 0
    System::Call 'uxtheme::SetWindowTheme(p r0, w "DarkMode_Explorer", p 0)'
    ${Place} 328 ${BUTTON_Y} 100 ${BUTTON_H}
    System::Call 'user32::SetWindowPos(p r0, p 0, i $Place.X, i $Place.Y, i $Place.W, i $Place.H, i 0x54)'
  ${EndIf}
  Pop $0
FunctionEnd

; Fills then outlines a rounded rectangle (arguments: Shape.*).
Function ${UN}ThemeRoundRect
  System::Store S
  IntOp $1 $Shape.Radius * 2
  IntOp $2 $Shape.X + $Shape.W
  IntOp $2 $2 - $1
  IntOp $3 $Shape.Y + $Shape.H
  IntOp $3 $3 - $1
  System::Call 'gdiplus::GdipCreatePath(i 0, *p.r0)'
  ; Angles are floats: 180, 270, 0 and 90 degrees, each arc covering 90.
  System::Call 'gdiplus::GdipAddPathArcI(p r0, i $Shape.X, i $Shape.Y, i r1, i r1, i 0x43340000, i 0x42B40000)'
  System::Call 'gdiplus::GdipAddPathArcI(p r0, i r2, i $Shape.Y, i r1, i r1, i 0x43870000, i 0x42B40000)'
  System::Call 'gdiplus::GdipAddPathArcI(p r0, i r2, i r3, i r1, i r1, i 0, i 0x42B40000)'
  System::Call 'gdiplus::GdipAddPathArcI(p r0, i $Shape.X, i r3, i r1, i r1, i 0x42B40000, i 0x42B40000)'
  System::Call 'gdiplus::GdipClosePathFigure(p r0)'
  ${If} $Shape.Fill <> 0
    System::Call 'gdiplus::GdipCreateSolidFill(i $Shape.Fill, *p.r4)'
    System::Call 'gdiplus::GdipFillPath(p $Shape.Graphics, p r4, p r0)'
    System::Call 'gdiplus::GdipDeleteBrush(p r4)'
  ${EndIf}
  System::Call 'gdiplus::GdipCreatePen1(i $Shape.Line, i $Shape.LineWidth, i 2, *p.r4)'
  System::Call 'gdiplus::GdipDrawPath(p $Shape.Graphics, p r4, p r0)'
  System::Call 'gdiplus::GdipDeletePen(p r4)'
  System::Call 'gdiplus::GdipDeletePath(p r0)'
  System::Store L
FunctionEnd

; Paints a button or a check box (NM_CUSTOMDRAW).
Function ${UN}ThemePaint
  Pop $Paint.Control
  Pop $Paint.Code
  Pop $Paint.Info
  ${If} $Paint.Code <> ${NM_CUSTOMDRAW}
    Return
  ${EndIf}
  System::Store S
  ; NMCUSTOMDRAW: stage, device, rectangle, state.
  System::Call '*$Paint.Info(p, p, i, i.r0, p.r1, i, i, i.r2, i.r3, p, i.r4)'
  ${If} $0 <> ${CDDS_PREPAINT}
    System::Store L
    Return
  ${EndIf}
  nsDialogs::GetUserData $Paint.Control
  Pop $5 ; role

  IntOp $0 $Paint.Info + 20 ; the rectangle inside NMCUSTOMDRAW
  System::Call 'user32::FillRect(p r1, p r0, p $Theme.Brush)'
  SendMessage $Paint.Control ${WM_GETFONT} 0 0 $0
  System::Call 'gdi32::SelectObject(p r1, p r0)'
  System::Call 'gdi32::SetBkMode(p r1, i 1)'
  System::Call 'gdiplus::GdipCreateFromHDC(p r1, *p.r0)'
  StrCpy $Shape.Graphics $0
  System::Call 'gdiplus::GdipSetSmoothingMode(p $Shape.Graphics, i 4)'

  IntOp $6 $4 & ${CDIS_HOT}
  IntOp $7 $4 & ${CDIS_DISABLED}
  IntOp $8 $2 - 1 ; width and height of an outline that fits the control
  IntOp $9 $3 - 1

  ${If} $5 == "check"
    ${Px} $R0 18
    IntOp $R1 $3 - $R0
    IntOp $R1 $R1 / 2 ; top of the box
    SendMessage $Paint.Control ${BM_GETCHECK} 0 0 $R2
    ${If} $R2 = 1
      ${RoundRect} 0 $R1 $R0 $R0 4 ${ARGB_BLUE} ${ARGB_BLUE} ${LINE_THIN}
      ; Tick: three points on the box's 18 pixel grid.
      ${Px} $R3 4
      ${Px} $R4 9
      ${Px} $R5 8
      ${Px} $R6 13
      ${Px} $R7 14
      ${Px} $R8 6
      IntOp $R4 $R4 + $R1
      IntOp $R6 $R6 + $R1
      IntOp $R8 $R8 + $R1
      System::Call '*(i R3, i R4, i R5, i R6, i R7, i R8) p.R3'
      System::Call 'gdiplus::GdipCreatePen1(i ${ARGB_BLUE_INK}, i $Theme.ThickLine, i 2, *p.R6)'
      System::Call 'gdiplus::GdipDrawLinesI(p $Shape.Graphics, p R6, p R3, i 3)'
      System::Call 'gdiplus::GdipDeletePen(p R6)'
      System::Free $R3
    ${ElseIf} $6 <> 0
      ${RoundRect} 0 $R1 $R0 $R0 4 ${ARGB_HOVER} ${ARGB_TEXT} ${LINE_THIN}
    ${Else}
      ${RoundRect} 0 $R1 $R0 $R0 4 ${ARGB_SURFACE} ${ARGB_FIELD_LINE} ${LINE_THIN}
    ${EndIf}
    ${Px} $R0 28
    ${PaintText} r1 $R0 0 $2 $3 ${GDI_TEXT} ${DT_LEFT_MIDDLE} ""
  ${ElseIf} $5 == "primary"
  ${OrIf} $5 == "danger"
    ${If} $5 == "primary"
      StrCpy $R0 ${ARGB_BLUE}
      ${IfThen} $6 <> 0 ${|} StrCpy $R0 ${ARGB_BLUE_HOVER} ${|}
    ${Else}
      StrCpy $R0 ${ARGB_RED}
      ${IfThen} $6 <> 0 ${|} StrCpy $R0 ${ARGB_RED_HOVER} ${|}
    ${EndIf}
    ${RoundRect} 0 0 $8 $9 6 $R0 $R0 ${LINE_THIN}
    ${PaintText} r1 0 0 $2 $3 ${GDI_BLUE_INK} ${DT_CENTER_MIDDLE} ""
  ${Else}
    StrCpy $R0 ${ARGB_SURFACE}
    ${IfThen} $6 <> 0 ${|} StrCpy $R0 ${ARGB_HOVER} ${|}
    ${RoundRect} 0 0 $8 $9 6 $R0 ${ARGB_LINE} ${LINE_THIN}
    ${If} $5 == "folder"
      ; The folder, and what a click does when it can still change.
      ${Px} $R0 12
      ${Px} $R1 72
      IntOp $R2 $2 - $R0
      ${If} $7 = 0
        ${PaintText} r1 0 0 $R2 $3 ${GDI_BLUE} ${DT_RIGHT_MIDDLE} "$(changeFolder)"
        IntOp $R2 $R2 - $R1
        ${PaintText} r1 $R0 0 $R2 $3 ${GDI_TEXT} ${DT_LEFT_MIDDLE}|${DT_PATH_ELLIPSIS} ""
      ${Else}
        ${PaintText} r1 $R0 0 $R2 $3 ${GDI_SOFT} ${DT_LEFT_MIDDLE}|${DT_PATH_ELLIPSIS} ""
      ${EndIf}
    ${Else}
      ${PaintText} r1 0 0 $2 $3 ${GDI_TEXT} ${DT_CENTER_MIDDLE} ""
    ${EndIf}
  ${EndIf}

  ; Focus ring, once the keyboard is used (Windows then clears UISF_HIDEFOCUS).
  IntOp $0 $4 & ${CDIS_FOCUS}
  SendMessage $Paint.Control ${WM_QUERYUISTATE} 0 0 $R0
  IntOp $R0 $R0 & 1
  ${If} $0 <> 0
  ${AndIf} $R0 = 0
    ${Px} $R0 1
    IntOp $R2 $9 - $R0
    IntOp $R2 $R2 - $R0
    ${If} $5 == "check"
      ; Around the text only.
      System::Call 'user32::GetWindowTextW(p $Paint.Control, w .R9, i 1024)'
      System::Call '*(i 0, i 0, i 0, i 0) p.R8'
      System::Call 'user32::DrawTextW(p r1, w R9, i -1, p R8, i ${DT_LEFT_MIDDLE}|${DT_CALCRECT})'
      System::Call '*$R8(i, i, i.R1, i)'
      System::Free $R8
      ${Px} $R0 10
      IntOp $R1 $R1 + $R0
      ${Px} $R3 23
      ${Px} $R0 1
    ${Else}
      StrCpy $R3 $R0
      IntOp $R1 $8 - $R0
      IntOp $R1 $R1 - $R0
    ${EndIf}
    ${RoundRect} $R3 $R0 $R1 $R2 5 0 ${ARGB_TEXT} $Theme.ThickLine
  ${EndIf}

  System::Call 'gdiplus::GdipDeleteGraphics(p $Shape.Graphics)'
  System::Store L
  ${NSD_Return} ${CDRF_SKIPDEFAULT}
FunctionEnd

!macroend
