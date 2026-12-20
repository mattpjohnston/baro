use gpui::{
    App, Bounds, Div, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, Pixels,
    Role, Window,
};

// Keyboard focus alone does not constrain a screen reader's browse cursor.
// Keep the same element identity and layout while a dialog hides this subtree.
pub(super) struct Dashboard {
    pub content: Div,
    pub covered: bool,
}

impl Element for Dashboard {
    type RequestLayoutState = <Div as Element>::RequestLayoutState;
    type PrepaintState = <Div as Element>::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some("dashboard".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.content.source_location()
    }

    fn a11y_role(&self) -> Option<Role> {
        self.covered.then_some(Role::Group)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_hidden();
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.content.request_layout(id, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.content
            .prepaint(id, inspector, bounds, layout, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.content
            .paint(id, inspector, bounds, layout, prepaint, window, cx);
    }
}
