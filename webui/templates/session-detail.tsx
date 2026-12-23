export default function SessionDetail(props) {
  return (
    <div id="session-detail" data-session-id={props.id} class="flex flex-col md:h-full">
      {props.header}
      {props.sync}
      {props.trustBand}
      <div id={`ask-panel-${props.id}`}>
        {props.askPanel}
      </div>
      <pre id={`plan-progress-${props.id}`} class="px-4 md:px-6 py-2 text-xs font-mono whitespace-pre-wrap text-gray-500 dark:text-gray-400 max-h-40 overflow-auto"></pre>
      <div id={`editor-${props.id}`} class="px-4 md:px-6">
        {props.editor}
      </div>
      <div id={`settings-${props.id}`} class="px-4 md:px-6">
        {props.settings}
      </div>
      <nav role="tablist" class="flex border-b border-gray-200 dark:border-gray-800">
        <button
          type="button"
          role="tab"
          hx-get={props.tabHrefs.info}
          hx-target={`#tab-panel-${props.id}`}
          hx-swap="innerHTML"
          hx-push-url={props.pushHrefs.info}
          aria-selected={props.activeTab === "info" ? "true" : "false"}
          class="cruise-tab px-4 py-2 text-xs font-medium transition-colors"
        >
          {props.t.session.info}
        </button>
        <button
          type="button"
          role="tab"
          hx-get={props.tabHrefs.dag}
          hx-target={`#tab-panel-${props.id}`}
          hx-swap="innerHTML"
          hx-push-url={props.pushHrefs.dag}
          aria-selected={props.activeTab === "dag" ? "true" : "false"}
          class="cruise-tab px-4 py-2 text-xs font-medium transition-colors"
        >
          {props.t.session.graph}
        </button>
        <button
          type="button"
          role="tab"
          hx-get={props.tabHrefs.plan}
          hx-target={`#tab-panel-${props.id}`}
          hx-swap="innerHTML"
          hx-push-url={props.pushHrefs.plan}
          aria-selected={props.activeTab === "plan" ? "true" : "false"}
          class="cruise-tab px-4 py-2 text-xs font-medium transition-colors"
        >
          {props.t.session.plan}
        </button>
        <button
          type="button"
          role="tab"
          hx-get={props.tabHrefs.log}
          hx-target={`#tab-panel-${props.id}`}
          hx-swap="innerHTML"
          hx-push-url={props.pushHrefs.log}
          aria-selected={props.activeTab === "log" ? "true" : "false"}
          class="cruise-tab px-4 py-2 text-xs font-medium transition-colors"
        >
          {props.t.session.log}
        </button>
        <button
          type="button"
          role="tab"
          hx-get={props.tabHrefs.diff}
          hx-target={`#tab-panel-${props.id}`}
          hx-swap="innerHTML"
          hx-push-url={props.pushHrefs.diff}
          aria-selected={props.activeTab === "diff" ? "true" : "false"}
          class="cruise-tab px-4 py-2 text-xs font-medium transition-colors"
        >
          Diff
        </button>
      </nav>
      <div class="md:flex-1 md:min-h-0 md:overflow-auto">
        <div id={`quint-review-${props.id}`}>{props.quintReview}</div>
        <div id={`tab-panel-${props.id}`}>{props.tabPanel}</div>
      </div>
    </div>
  );
}
