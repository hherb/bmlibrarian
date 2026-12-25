# Paper Weight Assessment Laboratory User Guide

## Overview

The Paper Weight Assessment Laboratory is a graphical application for evaluating and validating paper weight assessments. It provides a visual interface for:

- Searching and selecting documents from the database
- Running paper weight assessments with real-time progress tracking
- Inspecting detailed audit trails for each assessment
- Configuring dimension weights
- Exporting results to Markdown or JSON formats

## Getting Started

### Launching the Laboratory

```bash
uv run python scripts/paper_weight_lab.py
```

### System Requirements

- Python 3.12 or later
- PySide6 (Qt for Python)
- PostgreSQL database with BMLibrarian schema
- Ollama server running for LLM-based assessments

## User Interface

### Document Selection

The top section provides two ways to select documents:

1. **Search**: Enter a PMID, DOI, or title keywords and press Enter or click "Search"
   - Numeric queries are treated as PMIDs
   - Queries starting with "10." or containing "/" are treated as DOIs
   - Other queries search by title

2. **Recent Assessments**: Select from the dropdown of recently assessed
   documents. Each entry shows the paper's weight, or "[needs re-assessment]"
   when the stored assessment will be run again (see "Assessment Errors" below).

If the selected document has no full text, the lab offers to search for its
PDF online, as the "🔍 Find PDF" button on document cards does. The
downloaded PDF is checked against the document's DOI, PMID and title. If it
looks like a different paper, you are asked what to do: accept it, reject
it, retry, save a copy, upload your own file, or attach it to the matching
document if that is in the database. A DOI found by title search is saved
only when the PDF matches. Closing the search window stops the search. If no
new PDF is attached, the assessment uses the abstract; select the document
again to search again.

### Selected Document Display

Once a document is selected, you'll see:
- **Title**: Full document title
- **Metadata**: Authors, year, PMID, DOI
- **Show Abstract**: Toggle to view the abstract

### Action Buttons

- **Assess Paper Weight**: Run a new assessment (uses cache if available)
- **Force Re-assess**: Run assessment without using cached results
- **Configure Weights**: Adjust dimension weights for the final score calculation

### Assessment Progress

During assessment, progress indicators show the status of each dimension:
- ⊡ Pending
- ⟳ Analyzing...
- ✓ Complete with score
- ✗ Error

### Results Visualization

After assessment completes:
- **Final Weight**: Combined score (0-10 scale)
- **Version**: Assessment methodology version
- **Timestamp**: When the assessment was performed
- **Dimension Breakdown**: Individual scores for each dimension

### Audit Trail

The expandable tree view shows:
- Each dimension with its total score
- Component assessments that contributed to the score
- Extracted values and evidence text
- LLM reasoning (where applicable)

#### Accessing Full Text

No information is hidden by truncation. To view complete text:

1. **Tooltips**: Hover over any cell to see the full untruncated text
2. **Double-click**: Double-click any row to open a dialog with full details
3. **Right-click**: Right-click for context menu options:
   - "Copy Cell Text" - Copy the cell content to clipboard
   - "View Full Details..." - Open the full text dialog

### Export Options

- **Export Report (Markdown)**: Generate a human-readable report
- **Export JSON**: Export structured data for further analysis

## Assessment Dimensions

The paper weight assessment evaluates five dimensions:

### 1. Study Design (25% weight)
Evaluates the research methodology:
- Systematic review/meta-analysis: 10/10
- Randomized controlled trial: 8/10
- Prospective cohort: 6/10
- Retrospective cohort: 5/10
- Case-control: 4/10
- Cross-sectional: 3/10
- Case series: 2/10
- Case report: 1/10

### 2. Sample Size (15% weight)
Evaluates statistical power:
- Base score from log10(n) * 2.0
- Bonus for power calculation: +2.0
- Bonus for confidence interval reporting: +0.5

### 3. Methodological Quality (30% weight)
LLM-assessed components:
- Randomization: up to 2.0 points
- Blinding: up to 3.0 points
- Allocation concealment: up to 1.5 points
- Protocol preregistration: up to 1.5 points
- Intention-to-treat analysis: up to 1.0 point
- Attrition handling: up to 1.0 point

### 4. Risk of Bias (20% weight)
LLM-assessed domains (inverted scale: 10 = low risk):
- Selection bias: up to 2.5 points
- Performance bias: up to 2.5 points
- Detection bias: up to 2.5 points
- Reporting bias: up to 2.5 points

### 5. Replication Status (10% weight)
Based on database records:
- Not replicated: 0/10
- Replicated once (comparable quality): 5/10
- Replicated 2+ times: 8/10
- Replicated with higher quality: 10/10

## Configuring Dimension Weights

Click "Configure Weights" to adjust the relative importance of each dimension:

1. Use sliders to adjust each weight (0.00 to 1.00)
2. Ensure weights sum to 1.0 (shown in status)
3. Click OK to apply
4. Use "Force Re-assess" to apply new weights to current document

## Tips for Effective Use

### Batch Validation
1. Keep a list of diverse papers (RCTs, cohorts, case reports)
2. Assess each and compare scores
3. Use the audit trail to identify scoring issues
4. Refine prompts or weights as needed

### Identifying Issues
- Check the audit trail for unexpected values
- Review LLM reasoning for accuracy
- Compare similar papers to ensure consistency

### Export and Analysis
- Export JSON for programmatic analysis
- Export Markdown for reports or documentation
- Use the audit trail to document assessment decisions

## Troubleshooting

### Agent Not Available
If you see "Paper weight assessment agent is not initialized":
- Verify Ollama is running
- Check your `~/.bmlibrarian/config.json` configuration
- Ensure the required model is available

### Database Connection Errors
A database failure is reported as such: a "Search Failed" or "Could Not
Load Document" message with the error text, or "Could not load recent
assessments (see log)" in the recent-assessments list. "No Results" and
"Document Not Found" mean the query ran and matched nothing. On a database
error:
- Verify PostgreSQL is running
- Check database credentials in your environment
- Ensure the `paper_weights` schema exists

If reading a cached assessment fails (for example a damaged stored row),
**Assess Paper Weight** reports the error instead of silently re-assessing;
use **Force Re-assess** to bypass the cache and replace the stored result.

### Assessment Errors
If any step fails (a database query, creating the document's embeddings,
an LLM call, or an LLM reply that cannot be parsed or lacks the requested
fields), the assessment stops and an "Assessment Error" message shows the
cause. A document with no abstract and no full text cannot be assessed and
fails the same way. Nothing is stored, so running **Assess Paper Weight**
again retries it. A failed step is never filled in with a neutral or zero
score; a study type the LLM reports as "unknown" still gets the neutral
study-design score.

Assessments stored before this fix may contain such placeholder scores.
Their audit trail says "LLM assessment failed", "LLM extraction failed" or
"No document text available for LLM extraction" (the last also appeared
when a database error hid the document's text), or has an "error" entry.
Older assessments without such a note are also re-assessed when their
study type is a label outside the known types (for example the free-text
"cohort study" instead of "cohort_prospective"), when the
methodological-quality part is missing, or when the methodological-quality
or risk-of-bias part lists other items than the ones asked for. Such a
stored assessment is no longer reused: **Assess Paper Weight** (and a
systematic review) re-assesses the paper and replaces it. Until then
**Recent Assessments** lists it as "[needs re-assessment]" in place of its
weight; hover over the entry to see why. The same label marks an assessment
made by an older version of the method, until the paper is assessed again.

Assessments made with the older keyword-based extraction (before November
2025) may hold a sample size written with a thousands separator cut at the
comma ("1,234 patients" read as 234). They are still reused; use **Force
Re-assess** to replace one.

### LLM Timeout
If assessments take too long or timeout:
- Check Ollama server status
- Try a smaller/faster model
- Check system resources

## Keyboard Shortcuts

- **Enter** in search box: Quick search
- **Escape**: Close dialogs

## Related Documentation

- [Paper Weight Implementation Guide](../developers/paper_weight_implementation_guide.md)
- [Paper Weight Step 7: Qt Laboratory GUI](../developers/paper_weight_step7_qt_laboratory_gui.md)
- [Study Assessment Guide](study_assessment_guide.md)
