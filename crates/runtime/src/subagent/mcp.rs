use super::SubagentHost;

impl SubagentHost {
    pub fn mcp_invoke(&self, args: &[String]) -> Result<String, String> {
        let Some(resolver) = self.resolver.get() else {
            return Err("mcp is unavailable in this session".to_owned());
        };
        resolver.mcp_invoke(args)
    }

    pub fn mcp_edit(&self, edit: crate::fetch::McpEdit) -> Result<String, String> {
        let Some(resolver) = self.resolver.get() else {
            return Err("mcp config edits are unavailable in this session".to_owned());
        };
        resolver.mcp_edit(edit)
    }
}
