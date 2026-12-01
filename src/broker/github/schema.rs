//! GitHub's GraphQL output types and where each object type stands
//! against the repo fence (docs/architecture/credentials/gh.md, *The type
//! graph*).
//!
//! `type-graph.json` is GitHub's public schema reduced by
//! `scripts/gh-type-graph.py` to every object, interface and union
//! reachable from `Query` and `Mutation`: each field's named return type,
//! each abstract type's possible object types, the fields returning lists
//! and those taking a required argument. A field whose type isn't in the
//! graph is a leaf.
//!
//! [`class_of`] places an object type: derived from the graph where a rule
//! can tell ([`derived`]), else from the hand tables ([`OWNED`], [`FREE`],
//! [`CONTAINED`], [`DENIED`]). The tests hold every reachable object type
//! to exactly one class.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Repository,
    Owned(&'static [&'static str]),
    Free,
    Denied,
}

#[derive(Deserialize)]
struct Graph {
    objects: BTreeMap<String, BTreeMap<String, String>>,
    interfaces: BTreeMap<String, Interface>,
    unions: BTreeMap<String, Vec<String>>,
    #[cfg_attr(not(test), allow(dead_code, reason = "only the tests ask"))]
    lists: BTreeMap<String, BTreeSet<String>>,
    required: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Deserialize)]
struct Interface {
    fields: BTreeMap<String, String>,
    possible: Vec<String>,
}

fn graph() -> &'static Graph {
    static GRAPH: OnceLock<Graph> = OnceLock::new();
    GRAPH.get_or_init(|| serde_json::from_str(include_str!("type-graph.json")).expect("type-graph.json parses"))
}

fn fields_of(ty: &str) -> Option<&'static BTreeMap<String, String>> {
    let g = graph();
    g.objects.get(ty).or_else(|| g.interfaces.get(ty).map(|i| &i.fields))
}

pub fn field_type(ty: &str, field: &str) -> Option<&'static str> {
    match (ty, field) {
        (_, "__typename") if is_composite(ty) => return Some("String"),
        ("Query", "__schema") => return Some("__Schema"),
        ("Query", "__type") => return Some("__Type"),
        _ => {}
    }
    fields_of(ty)?.get(field).map(String::as_str)
}

#[cfg_attr(not(test), allow(dead_code, reason = "only the tests ask"))]
pub fn is_list(ty: &str, field: &str) -> bool {
    graph().lists.get(ty).is_some_and(|f| f.contains(field))
}

pub fn takes_required_argument(ty: &str, field: &str) -> bool {
    graph().required.get(ty).is_some_and(|f| f.contains(field))
}

pub fn possible(ty: &str) -> &'static [String] {
    let g = graph();
    match g.interfaces.get(ty) {
        Some(i) => &i.possible,
        None => g.unions.get(ty).map_or(&[], Vec::as_slice),
    }
}

pub fn interfaces() -> impl Iterator<Item = &'static str> {
    graph().interfaces.keys().map(String::as_str)
}

pub fn is_object(ty: &str) -> bool {
    graph().objects.contains_key(ty)
}

pub fn is_abstract(ty: &str) -> bool {
    let g = graph();
    g.interfaces.contains_key(ty) || g.unions.contains_key(ty)
}

pub fn is_composite(ty: &str) -> bool {
    is_object(ty) || is_abstract(ty)
}

pub fn class_of(ty: &str) -> Option<Class> {
    if !is_object(ty) {
        return None;
    }
    derived(ty).or_else(|| hand(ty).first().copied())
}

fn derived(ty: &str) -> Option<Class> {
    if ty == "Repository" {
        return Some(Class::Repository);
    }
    if ty == "PageInfo" || ["Connection", "Edge", "Payload"].iter().any(|s| ty.ends_with(s)) {
        return Some(Class::Free);
    }
    (field_type(ty, "repository") == Some("Repository") && !takes_required_argument(ty, "repository"))
        .then_some(Class::Owned(&["repository"]))
}

fn hand(ty: &str) -> Vec<Class> {
    let mut out: Vec<Class> = OWNED.iter().filter(|(t, _)| *t == ty).map(|(_, p)| Class::Owned(p)).collect();
    for (table, class) in [(FREE, Class::Free), (CONTAINED, Class::Free), (DENIED, Class::Denied)] {
        out.extend(table.iter().filter(|t| **t == ty).map(|_| class));
    }
    out
}

pub const OWNED: &[(&str, &[&str])] = &[
    ("AddedToMergeQueueEvent", &["pullRequest"]),
    ("AddedToStackEvent", &["pullRequest"]),
    ("AssignedEvent", &["assignable"]),
    ("AutoMergeDisabledEvent", &["pullRequest"]),
    ("AutoMergeEnabledEvent", &["pullRequest"]),
    ("AutoMergeRequest", &["pullRequest"]),
    ("AutoRebaseEnabledEvent", &["pullRequest"]),
    ("AutoSquashEnabledEvent", &["pullRequest"]),
    ("AutomaticBaseChangeFailedEvent", &["pullRequest"]),
    ("AutomaticBaseChangeSucceededEvent", &["pullRequest"]),
    ("BaseRefChangedEvent", &["pullRequest"]),
    ("BaseRefDeletedEvent", &["pullRequest"]),
    ("BaseRefForcePushedEvent", &["pullRequest"]),
    ("BlockedByAddedEvent", &["blockingIssue"]),
    ("BlockedByRemovedEvent", &["blockingIssue"]),
    ("BlockingAddedEvent", &["blockedIssue"]),
    ("BlockingRemovedEvent", &["blockedIssue"]),
    ("BranchProtectionRuleConflict", &["branchProtectionRule"]),
    ("BypassForcePushAllowance", &["branchProtectionRule"]),
    ("BypassPullRequestAllowance", &["branchProtectionRule"]),
    ("ClosedEvent", &["closable"]),
    ("Comparison", &["baseTarget"]),
    ("ConnectedEvent", &["subject"]),
    ("ConvertToDraftEvent", &["pullRequest"]),
    ("ConvertedToDiscussionEvent", &["discussion"]),
    ("CreatedIssueContribution", &["issue"]),
    ("CreatedPullRequestContribution", &["pullRequest"]),
    ("CrossReferencedEvent", &["target"]),
    ("DemilestonedEvent", &["subject"]),
    ("DeployedEvent", &["pullRequest"]),
    ("DeploymentEnvironmentChangedEvent", &["pullRequest"]),
    ("DeploymentStatus", &["deployment"]),
    ("DisconnectedEvent", &["subject"]),
    ("DiscussionComment", &["discussion"]),
    ("DiscussionPoll", &["discussion"]),
    ("DiscussionPollOption", &["poll"]),
    ("HeadRefDeletedEvent", &["pullRequest"]),
    ("HeadRefForcePushedEvent", &["pullRequest"]),
    ("HeadRefRestoredEvent", &["pullRequest"]),
    ("IssueCommentPinnedEvent", &["issueComment"]),
    ("IssueCommentUnpinnedEvent", &["issueComment"]),
    ("LabeledEvent", &["labelable"]),
    ("LinkedBranch", &["ref"]),
    ("LockedEvent", &["lockable"]),
    ("MarkedAsDuplicateEvent", &["duplicate"]),
    ("MergeQueueEntry", &["pullRequest"]),
    ("MergedEvent", &["pullRequest"]),
    ("MilestonedEvent", &["subject"]),
    ("PackageFile", &["packageVersion"]),
    ("PackageTag", &["version"]),
    ("PackageVersion", &["package"]),
    ("ParentIssueAddedEvent", &["parent"]),
    ("ParentIssueRemovedEvent", &["parent"]),
    ("PendingLabelSuggestion", &["label"]),
    ("PinnedEvent", &["issue"]),
    ("PinnedIssueComment", &["issue"]),
    ("PullRequestCommit", &["pullRequest"]),
    ("PullRequestRevisionMarker", &["pullRequest"]),
    ("PullRequestStackEntry", &["pullRequest"]),
    ("PushAllowance", &["branchProtectionRule"]),
    ("Reaction", &["reactable"]),
    ("ReactionGroup", &["subject"]),
    ("ReadyForReviewEvent", &["pullRequest"]),
    ("ReferencedEvent", &["subject"]),
    ("ReleaseAsset", &["release"]),
    ("RemovedFromMergeQueueEvent", &["pullRequest"]),
    ("RemovedFromStackEvent", &["pullRequest"]),
    ("RenamedTitleEvent", &["subject"]),
    ("ReopenedEvent", &["closable"]),
    ("RepositoryInvitation", &["repository"]),
    ("ReviewDismissalAllowance", &["branchProtectionRule"]),
    ("ReviewDismissedEvent", &["pullRequest"]),
    ("ReviewRequest", &["pullRequest"]),
    ("ReviewRequestRemovedEvent", &["pullRequest"]),
    ("ReviewRequestedEvent", &["pullRequest"]),
    ("Status", &["commit"]),
    ("StatusCheckRollup", &["commit"]),
    ("StatusContext", &["commit"]),
    ("SubIssueAddedEvent", &["subIssue"]),
    ("SubIssueRemovedEvent", &["subIssue"]),
    ("TransferredEvent", &["issue"]),
    ("UnassignedEvent", &["assignable"]),
    ("UnlabeledEvent", &["labelable"]),
    ("UnlockedEvent", &["lockable"]),
    ("UnmarkedAsDuplicateEvent", &["duplicate"]),
    ("UnpinnedEvent", &["issue"]),
    ("WorkflowRun", &["checkSuite"]),
    ("WorkflowRunFile", &["run"]),
];

pub const FREE: &[&str] = &[
    "App",
    "Bot",
    "CVSS",
    "CWE",
    "CodeOfConduct",
    "ContributionCalendar",
    "ContributionCalendarDay",
    "ContributionCalendarMonth",
    "ContributionCalendarWeek",
    "ContributionsCollection",
    "CopilotEndpoints",
    "CvssSeverities",
    "EPSS",
    "GenericHovercardContext",
    "GitHubMetadata",
    "Hovercard",
    "IssueType",
    "JoinedGitHubContribution",
    "Language",
    "License",
    "LicenseRule",
    "Mannequin",
    "MarketplaceCategory",
    "MarketplaceListing",
    "Mutation",
    "Organization",
    "OrganizationTeamsHovercardContext",
    "OrganizationsHovercardContext",
    "ProfileItemShowcase",
    "PublicKey",
    "Query",
    "RateLimit",
    "RepositoryCopilotCodeReviewEffort",
    "RepositoryCopilotCodeReviewSettings",
    "RepositoryInteractionAbility",
    "RepositoryTopic",
    "RestrictedContribution",
    "SecurityAdvisory",
    "SecurityAdvisoryIdentifier",
    "SecurityAdvisoryPackage",
    "SecurityAdvisoryPackageVersion",
    "SecurityAdvisoryReference",
    "SecurityVulnerability",
    "SocialAccount",
    "SponsorsGoal",
    "SponsorsListingFeaturedItem",
    "SponsorsTier",
    "Team",
    "Topic",
    "User",
    "UserListSuggestion",
    "UserStatus",
    "ViewerHovercardContext",
];

pub const CONTAINED: &[&str] = &[
    "ActorLocation",
    "Blame",
    "BlameRange",
    "BranchNamePatternParameters",
    "CheckAnnotation",
    "CheckAnnotationPosition",
    "CheckAnnotationSpan",
    "CheckRunStateCount",
    "CheckStep",
    "CodeCoverageParameters",
    "CodeQualityParameters",
    "CodeScanningParameters",
    "CodeScanningTool",
    "CommitAuthorEmailPatternParameters",
    "CommitMessagePatternParameters",
    "CommitterEmailPatternParameters",
    "ContentWarning",
    "ContributingGuidelines",
    "CopilotCodeReviewParameters",
    "CopilotCodeReviewSource",
    "DependabotUpdateError",
    "DeploymentProtectionRule",
    "DeploymentRequest",
    "DismissalRestriction",
    "FileExtensionRestrictionParameters",
    "FilePathRestrictionParameters",
    "FundingLink",
    "GitActor",
    "GpgSignature",
    "IssueDependenciesSummary",
    "IssueFieldTimelineOption",
    "IssueTemplate",
    "IssueUpdateIntent",
    "MaxFilePathLengthParameters",
    "MaxFileSizeParameters",
    "MergeQueueConfiguration",
    "MergeQueueParameters",
    "OrganizationPropertyConditionTarget",
    "OrganizationPropertyTargetDefinition",
    "PackageStatistics",
    "PackageVersionStatistics",
    "PermissionSource",
    "PlanningStatusCategory",
    "ProjectProgress",
    "ProjectV2ItemFieldLabelValue",
    "ProjectV2ItemFieldMilestoneValue",
    "ProjectV2ItemFieldPullRequestValue",
    "ProjectV2ItemFieldReviewerValue",
    "ProjectV2ItemFieldUserValue",
    "ProjectV2ItemIssueFieldValue",
    "ProjectV2IterationFieldConfiguration",
    "ProjectV2IterationFieldIteration",
    "ProjectV2MultiSelectFieldOption",
    "ProjectV2SingleSelectFieldOption",
    "ProjectV2SortBy",
    "ProjectV2SortByField",
    "ProjectV2ViewConfiguration",
    "PropertyTargetDefinition",
    "PullRequestChangedFile",
    "PullRequestCreationCapConfig",
    "PullRequestParameters",
    "RefNameConditionTarget",
    "RefUpdateRule",
    "RepositoryCodeowners",
    "RepositoryCodeownersError",
    "RepositoryContactLink",
    "RepositoryCustomPropertyValue",
    "RepositoryIdConditionTarget",
    "RepositoryNameConditionTarget",
    "RepositoryPlanFeatures",
    "RepositoryPropertyConditionTarget",
    "RepositoryRuleConditions",
    "RequiredDeploymentsParameters",
    "RequiredReviewerConfiguration",
    "RequiredStatusCheckDescription",
    "RequiredStatusChecksParameters",
    "SmimeSignature",
    "SshSignature",
    "StatusCheckConfiguration",
    "StatusContextStateCount",
    "SubIssuesSummary",
    "Submodule",
    "SuggestedReviewer",
    "SuggestedReviewerActor",
    "TagNamePatternParameters",
    "TextMatchHighlight",
    "UnknownSignature",
    "UpdateParameters",
    "UserEmailMetadata",
    "WorkflowFileReference",
    "WorkflowsParameters",
];

pub const DENIED: &[&str] = &[
    "AddedToProjectEvent",
    "AddedToProjectV2Event",
    "AnnouncementBanner",
    "CommentDeletedEvent",
    "ConvertedFromDraftEvent",
    "ConvertedNoteToIssueEvent",
    "DeployKey",
    "DeploymentReview",
    "DraftIssue",
    "Enterprise",
    "EnterpriseAdministratorInvitation",
    "EnterpriseBillingInfo",
    "EnterpriseCopilotCodeReviewPolicy",
    "EnterpriseIdentityProvider",
    "EnterpriseMemberInvitation",
    "EnterpriseOwnerInfo",
    "EnterpriseRepositoryInfo",
    "EnterpriseServerInstallation",
    "EnterpriseServerUserAccount",
    "EnterpriseServerUserAccountEmail",
    "EnterpriseServerUserAccountsUpload",
    "EnterpriseTeam",
    "EnterpriseUserAccount",
    "Environment",
    "ExternalIdentity",
    "ExternalIdentityAttribute",
    "ExternalIdentitySamlAttributes",
    "ExternalIdentityScimAttributes",
    "Gist",
    "GistComment",
    "GistFile",
    "IpAllowListEntry",
    "IssueFieldAddedEvent",
    "IssueFieldChangedEvent",
    "IssueFieldDate",
    "IssueFieldDateValue",
    "IssueFieldMultiSelect",
    "IssueFieldMultiSelectValue",
    "IssueFieldNumber",
    "IssueFieldNumberValue",
    "IssueFieldRemovedEvent",
    "IssueFieldSingleSelect",
    "IssueFieldSingleSelectOption",
    "IssueFieldSingleSelectValue",
    "IssueFieldText",
    "IssueFieldTextValue",
    "IssueTypeAddedEvent",
    "IssueTypeChangedEvent",
    "IssueTypeRemovedEvent",
    "MemberFeatureRequestNotification",
    "MembersCanDeleteReposClearAuditEntry",
    "MembersCanDeleteReposDisableAuditEntry",
    "MembersCanDeleteReposEnableAuditEntry",
    "MentionedEvent",
    "MigrationSource",
    "MovedColumnsInProjectEvent",
    "OIDCProvider",
    "OauthApplicationCreateAuditEntry",
    "OrgAddBillingManagerAuditEntry",
    "OrgAddMemberAuditEntry",
    "OrgBlockUserAuditEntry",
    "OrgConfigDisableCollaboratorsOnlyAuditEntry",
    "OrgConfigEnableCollaboratorsOnlyAuditEntry",
    "OrgCreateAuditEntry",
    "OrgDisableOauthAppRestrictionsAuditEntry",
    "OrgDisableSamlAuditEntry",
    "OrgDisableTwoFactorRequirementAuditEntry",
    "OrgEnableOauthAppRestrictionsAuditEntry",
    "OrgEnableSamlAuditEntry",
    "OrgEnableTwoFactorRequirementAuditEntry",
    "OrgInviteMemberAuditEntry",
    "OrgInviteToBusinessAuditEntry",
    "OrgOauthAppAccessApprovedAuditEntry",
    "OrgOauthAppAccessBlockedAuditEntry",
    "OrgOauthAppAccessDeniedAuditEntry",
    "OrgOauthAppAccessRequestedAuditEntry",
    "OrgOauthAppAccessUnblockedAuditEntry",
    "OrgRemoveBillingManagerAuditEntry",
    "OrgRemoveMemberAuditEntry",
    "OrgRemoveOutsideCollaboratorAuditEntry",
    "OrgRestoreMemberAuditEntry",
    "OrgRestoreMemberMembershipOrganizationAuditEntryData",
    "OrgRestoreMemberMembershipTeamAuditEntryData",
    "OrgUnblockUserAuditEntry",
    "OrgUpdateDefaultRepositoryPermissionAuditEntry",
    "OrgUpdateMemberAuditEntry",
    "OrgUpdateMemberRepositoryCreationPermissionAuditEntry",
    "OrgUpdateMemberRepositoryInvitationPermissionAuditEntry",
    "OrganizationCopilotCodeReviewDefaultEffort",
    "OrganizationCopilotCodeReviewPolicy",
    "OrganizationCopilotCodeReviewRunnerConfiguration",
    "OrganizationCopilotCodeReviewSettings",
    "OrganizationIdentityProvider",
    "OrganizationInvitation",
    "OrganizationMigration",
    "PendingAssigneeSuggestion",
    "PendingCloseSuggestion",
    "PendingFieldSuggestion",
    "PendingTypeSuggestion",
    "PlanningStatus",
    "Project",
    "ProjectCard",
    "ProjectColumn",
    "ProjectV2",
    "ProjectV2Field",
    "ProjectV2Item",
    "ProjectV2ItemFieldDateValue",
    "ProjectV2ItemFieldIterationValue",
    "ProjectV2ItemFieldMultiSelectValue",
    "ProjectV2ItemFieldNumberValue",
    "ProjectV2ItemFieldSingleSelectValue",
    "ProjectV2ItemFieldTextValue",
    "ProjectV2ItemStatusChangedEvent",
    "ProjectV2IterationField",
    "ProjectV2MultiSelectField",
    "ProjectV2SingleSelectField",
    "ProjectV2StatusUpdate",
    "ProjectV2View",
    "ProjectV2Workflow",
    "PullRequestStack",
    "RemovedFromProjectEvent",
    "RemovedFromProjectV2Event",
    "RepositoryCustomProperty",
    "RepositoryMigration",
    "RepositoryRule",
    "RepositoryRuleset",
    "RepositoryRulesetBypassActor",
    "RepositoryVisibilityChangeDisableAuditEntry",
    "RepositoryVisibilityChangeEnableAuditEntry",
    "ReviewStatusHovercardContext",
    "SavedReply",
    "SponsorAndLifetimeValue",
    "SponsorsActivity",
    "SponsorsListing",
    "SponsorsTierAdminInfo",
    "Sponsorship",
    "SponsorshipNewsletter",
    "StripeConnectAccount",
    "SubscribedEvent",
    "TeamAddMemberAuditEntry",
    "TeamChangeParentTeamAuditEntry",
    "TeamRemoveMemberAuditEntry",
    "TextMatch",
    "UnsubscribedEvent",
    "UserBlockedEvent",
    "UserContentEdit",
    "UserList",
    "UserNamespaceRepository",
    "VerifiableDomain",
    "Workflow",
];

#[cfg(test)]
mod tests;
