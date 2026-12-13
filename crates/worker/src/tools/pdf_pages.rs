//! Paginated, page-cited PDF reads.
//!
//! `read_pdf_pages` resolves a PDF artifact and returns at most
//! `MAX_PAGES_PER_CALL` pages per invocation: a `text` view (bounded,
//! page-cited extracted text) or an `image` view (PNG renders attached as
//! typed model inputs). PDFs are long documents; agents quote page numbers
//! from the output and iterate rather than inlining whole documents.

use anyhow::Context;
use async_trait::async_trait;
use nenjo::{Tool, ToolCategory, ToolOrigin, ToolResult};
use nenjo_models::ArtifactId;
use nenjo_platform::SensitivePayloadEncoder;
use nenjo_platform::artifact_tools::{
    PlatformArtifactToolsBackend, render_artifact_header, resolve_artifact_path,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::PdfConfig;
use crate::media::input_preparer::rendered_page_artifact;
use crate::media::pdf::{
    extract_pdf_text_pages, pdf_page_count, pdfium_available, render_pdf_pages_range,
};

/// Maximum pages returned by a single `read_pdf_pages` call.
const MAX_PAGES_PER_CALL: usize = 8;
const VIEW_TEXT: &str = "text";
const VIEW_IMAGE: &str = "image";

/// Paginated PDF reader that works for documents of any page count.
pub struct ReadPdfPagesTool<E> {
    backend: PlatformArtifactToolsBackend<E>,
    pdf_config: PdfConfig,
}

impl<E> ReadPdfPagesTool<E> {
    pub fn new(backend: PlatformArtifactToolsBackend<E>, pdf_config: PdfConfig) -> Self {
        Self {
            backend,
            pdf_config,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadPdfPagesArgs {
    selector: ReadPdfPagesSelector,
    pages: PagesArgs,
    #[serde(default = "default_view")]
    view: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ReadPdfPagesSelector {
    Path { path: String },
    ArtifactId { artifact_id: Uuid },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PagesArgs {
    start: usize,
    end: usize,
}

fn default_view() -> String {
    VIEW_TEXT.to_string()
}

#[async_trait]
impl<E> Tool for ReadPdfPagesTool<E>
where
    E: SensitivePayloadEncoder + Clone + Send + Sync + 'static,
{
    fn category(&self) -> ToolCategory {
        ToolCategory::Read
    }

    fn name(&self) -> &str {
        "read_pdf_pages"
    }

    fn description(&self) -> &str {
        "Read a bounded range of pages from a PDF artifact. Each call returns at most 8 pages: the 'text' view returns page-cited extracted text (no image route required), and the 'image' view attaches the page renders as typed inputs for visual inspection. Prefer this tool over read_artifact for PDF inputs; iterate with pages.start and never re-read pages you have already covered."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "selector": {
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "kind": {"const": "path"},
                                "path": {
                                    "type": "string",
                                    "minLength": 1,
                                    "description": "Organization-relative artifact catalog path."
                                }
                            },
                            "required": ["kind", "path"]
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "kind": {"const": "artifact_id"},
                                "artifact_id": {"type": "string", "format": "uuid"}
                            },
                            "required": ["kind", "artifact_id"]
                        }
                    ]
                },
                "pages": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "start": {"type": "integer", "minimum": 1, "description": "First page to return, one-based."},
                        "end": {"type": "integer", "minimum": 1, "description": "Last page to return, one-based; at most 7 pages after start."}
                    },
                    "required": ["start", "end"]
                },
                "view": {
                    "type": "string",
                    "enum": ["text", "image"],
                    "default": "text",
                    "description": "'text' returns page-cited bounded text; 'image' attaches the page renders as typed model inputs for visual inspection."
                }
            },
            "required": ["selector", "pages"]
        })
    }

    async fn execute(&self, args: Value) -> anyhow::Result<ToolResult> {
        let args: ReadPdfPagesArgs =
            serde_json::from_value(args).context("read_pdf_pages arguments are invalid")?;
        let (artifact_id, catalog_path) = match args.selector {
            ReadPdfPagesSelector::Path { path } => {
                let record = resolve_artifact_path(&self.backend.client, &path).await?;
                (record.artifact_id, Some(record.path))
            }
            ReadPdfPagesSelector::ArtifactId { artifact_id } => (artifact_id, None),
        };
        let org_id = match self.backend.cached_org_id {
            Some(org_id) => org_id,
            None => self.backend.client.current_org_id().await?,
        };
        let metadata = self
            .backend
            .materializer
            .resolve_metadata(org_id, ArtifactId::parse(artifact_id)?)
            .await?;
        let essence = metadata.reference().media_type().essence_str().to_string();
        anyhow::ensure!(
            essence == "application/pdf",
            "read_pdf_pages only supports application/pdf artifacts (got '{essence}'); use read_artifact for this format"
        );
        let materialized = self
            .backend
            .materializer
            .materialize_metadata(org_id, metadata.clone())
            .await?;
        let bytes = materialized.shared_bytes();

        let start_page = args.pages.start;
        let end_page = args.pages.end;
        anyhow::ensure!(
            start_page >= 1,
            "pages.start must be >= 1 (pages are one-based)"
        );
        anyhow::ensure!(
            end_page >= start_page,
            "pages.end must be >= pages.start (got start={start_page}, end={end_page})"
        );
        let page_count = pdf_page_count(bytes.clone()).await?;
        anyhow::ensure!(
            start_page <= page_count,
            "pages.start {start_page} is out of bounds; the PDF has {page_count} page(s)"
        );
        let end_page = end_page.min(page_count);
        anyhow::ensure!(
            end_page - start_page < MAX_PAGES_PER_CALL,
            "read_pdf_pages returns at most {MAX_PAGES_PER_CALL} pages per call; requested {start_page}-{} ({} pages)",
            args.pages.end,
            args.pages.end - start_page + 1
        );
        let header = render_artifact_header(&metadata, catalog_path.as_deref());
        match args.view.as_str() {
            VIEW_TEXT => {
                let chunk = extract_pdf_text_pages(bytes, start_page, end_page).await?;
                let mut output = format!(
                    "{header}type: pdf\nview: text\npages: {start_page}-{end_page} of {page_count}\n---\n"
                );
                for page in &chunk.pages {
                    output.push_str(&format!("--- PDF page {} ---\n", page.page.get()));
                    if page.text.trim().is_empty() {
                        output.push_str("[No embedded text was extracted from this page]\n");
                    } else {
                        output.push_str(&page.text);
                        if !page.text.ends_with('\n') {
                            output.push('\n');
                        }
                    }
                }
                if !pdfium_available() {
                    output.push_str(
                        "[PDF text extraction is unavailable in this environment; use view='image' to inspect the pages visually]\n",
                    );
                }
                Ok(ToolResult::success(output))
            }
            VIEW_IMAGE => {
                let chunk =
                    render_pdf_pages_range(bytes, &self.pdf_config, start_page, end_page).await?;
                let mut references = Vec::with_capacity(chunk.pages.len());
                for page in &chunk.pages {
                    let (reference, _bytes, _page_number) =
                        rendered_page_artifact(metadata.reference(), page, &self.pdf_config)?;
                    references.push(reference);
                }
                let output = format!(
                    "{header}type: pdf\nview: image\npages: {start_page}-{end_page} of {page_count}\n---\nThe immutable artifacts are attached as typed inputs for inspection (one per page).\nPDFs are paginated inputs; read at most {MAX_PAGES_PER_CALL} pages per call."
                );
                Ok(ToolResult::success(output).with_artifacts(references))
            }
            other => anyhow::bail!("read_pdf_pages view must be 'text' or 'image' (got '{other}')"),
        }
    }

    fn origin(&self) -> ToolOrigin {
        ToolOrigin::Platform
    }
}
