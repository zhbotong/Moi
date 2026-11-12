import { useId, useRef, type ReactNode, type RefObject } from 'react';
import { createPortal } from 'react-dom';
import { cn } from '../lib/cn';
import { IconButton } from './Button';
import { confirm } from './confirmCore';
import { useFocusTrap, usePresence } from './hooks';

interface OverlayProps {
  open: boolean;
  onClose: () => void;
  title?: ReactNode;
  description?: ReactNode;
  footer?: ReactNode;
  children?: ReactNode;
  width?: number;
  className?: string;
  closeOnMask?: boolean;
  /** 表单里有没写完的内容：点遮罩 / 按 Esc / 点右上角 × 时先问“放弃未保存的修改？”，别让填了一半的私钥一下子没了。
   *  表单自己的「取消」按钮是明确的放弃，不受影响 */
  dirty?: boolean;
  initialFocus?: RefObject<HTMLElement | null>;
  'aria-label'?: string;
}

/** 关闭前的把关：不脏就直接关，脏了先确认 */
function useGuardedClose(onClose: () => void, dirty?: boolean) {
  return () => {
    if (!dirty) {
      onClose();
      return;
    }
    void confirm({ title: '放弃未保存的修改？', description: '现在关闭，刚才填的内容会丢失。', confirmText: '放弃修改', cancelText: '继续编辑', danger: true }).then((ok) => ok && onClose());
  };
}

interface ModalProps extends OverlayProps {
  /** center：居中；top：靠上（命令面板） */
  placement?: 'center' | 'top';
  /** 不渲染标题栏与内边距（命令面板） */
  bare?: boolean;
  role?: 'dialog' | 'alertdialog';
}

/** 自绘对话框：遮罩 + 焦点陷阱 + Esc 关闭 + 出入场动画。替代 alert / confirm / <dialog> */
export function Modal({ open, onClose, title, description, footer, children, width = 440, className, closeOnMask = true, dirty, initialFocus, placement = 'center', bare, role = 'dialog', ...aria }: ModalProps) {
  const requestClose = useGuardedClose(onClose, dirty);
  const { mounted, visible } = usePresence(open, 200);
  const panel = useRef<HTMLDivElement>(null);
  const titleId = useId();
  useFocusTrap(panel, mounted && open, initialFocus);
  if (!mounted) return null;

  return createPortal(
    <div className="ov" data-state={visible ? 'open' : 'closed'} data-placement={placement}>
      <div className="ov-mask" onMouseDown={closeOnMask ? requestClose : undefined} />
      <div
        ref={panel}
        role={role}
        aria-modal="true"
        aria-labelledby={title ? titleId : undefined}
        aria-label={aria['aria-label']}
        tabIndex={-1}
        className={cn('modal', bare && 'bare', className)}
        style={{ width }}
        onKeyDown={(e) => {
          if (e.key === 'Escape') {
            e.stopPropagation();
            requestClose();
          }
        }}
      >
        {!bare && title && (
          <header className="modal-hd">
            <div className="modal-hd-text">
              <h2 id={titleId} className="modal-title">
                {title}
              </h2>
              {description && <div className="modal-desc">{description}</div>}
            </div>
            <IconButton icon="x" label="关闭" tip={false} size="sm" onClick={requestClose} />
          </header>
        )}
        {bare ? children : children != null && <div className="modal-bd">{children}</div>}
        {!bare && footer && <footer className="modal-ft">{footer}</footer>}
      </div>
    </div>,
    document.body,
  );
}

interface DrawerProps extends OverlayProps {
  side?: 'right' | 'left';
}

/** 自绘侧边抽屉 */
export function Drawer({ open, onClose, title, description, footer, children, width = 400, className, closeOnMask = true, dirty, initialFocus, side = 'right', ...aria }: DrawerProps) {
  const requestClose = useGuardedClose(onClose, dirty);
  const { mounted, visible } = usePresence(open, 260);
  const panel = useRef<HTMLDivElement>(null);
  const titleId = useId();
  useFocusTrap(panel, mounted && open, initialFocus);
  if (!mounted) return null;

  return createPortal(
    <div className="ov ov-drawer" data-state={visible ? 'open' : 'closed'} data-side={side}>
      <div className="ov-mask" onMouseDown={closeOnMask ? requestClose : undefined} />
      <aside
        ref={panel}
        role="dialog"
        aria-modal="true"
        aria-labelledby={title ? titleId : undefined}
        aria-label={aria['aria-label']}
        tabIndex={-1}
        className={cn('drawer', className)}
        style={{ width }}
        onKeyDown={(e) => {
          if (e.key === 'Escape') {
            e.stopPropagation();
            requestClose();
          }
        }}
      >
        <header className="drawer-hd">
          <div className="modal-hd-text">
            <h2 id={titleId} className="modal-title">
              {title}
            </h2>
            {description && <div className="modal-desc">{description}</div>}
          </div>
          <IconButton icon="x" label="关闭" tip={false} size="sm" onClick={requestClose} />
        </header>
        <div className="drawer-bd">{children}</div>
        {footer && <footer className="modal-ft">{footer}</footer>}
      </aside>
    </div>,
    document.body,
  );
}
