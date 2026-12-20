import { Component, type ErrorInfo, type ReactNode } from 'react';

import { IconAlert } from './icons';

interface Props {
  children: ReactNode;
}

interface State {
  error: Error | null;
}

/** 渲染异常兜底：给出可读提示与「重新加载」，而不是整页白屏。 */
export class ErrorBoundary extends Component<Props, State> {
  state: State = { error: null };

  static getDerivedStateFromError(error: Error): State {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo): void {
    console.error('控制台渲染异常', error, info.componentStack);
  }

  render(): ReactNode {
    if (!this.state.error) return this.props.children;
    return (
      <div className="fatal">
        <span className="fatal__icon" aria-hidden="true">
          <IconAlert size={22} />
        </span>
        <h1 className="fatal__title">控制台遇到了一个错误</h1>
        <p className="fatal__message">{this.state.error.message || '未知错误'}</p>
        <div className="fatal__actions">
          <button type="button" className="btn btn--primary btn--md" onClick={() => window.location.reload()}>
            重新加载
          </button>
          <button type="button" className="btn btn--secondary btn--md" onClick={() => this.setState({ error: null })}>
            重试渲染
          </button>
        </div>
      </div>
    );
  }
}

export default ErrorBoundary;
